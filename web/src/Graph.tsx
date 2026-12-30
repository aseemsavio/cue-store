import { memo, useCallback, useEffect, useRef, useState, type ChangeEvent } from 'react'
import { useNavigate } from 'react-router-dom'
import {
  ArrowUpRight,
  CircleAlert,
  Loader2,
  Maximize2,
  Minus,
  Network,
  Plus,
  RotateCcw,
  Search as SearchIcon,
  X,
} from 'lucide-react'
import {
  Background,
  BackgroundVariant,
  EdgeLabelRenderer,
  Handle,
  PanOnScrollMode,
  Position,
  ReactFlow,
  ReactFlowProvider,
  ViewportPortal,
  useReactFlow,
  useViewport,
  type Edge,
  type EdgeProps,
  type EdgeTypes,
  type Node,
  type NodeProps,
  type NodeTypes,
} from '@xyflow/react'
import '@xyflow/react/dist/base.css'
import {
  ApiError,
  api,
  type GraphEntity,
  type GraphEntityDetail,
  type GraphRelation,
  type GraphTraversePath,
  type Whoami,
} from './api'
import { useSpaces } from './space'
import {
  NODE_H,
  NODE_W,
  layoutFocus,
  layoutInitial,
  layoutRelationGeometry,
  placeNewNodes,
  type LayoutEdge,
  type LayoutPoint,
  type RelationGeometry,
  type RelationGeometryInput,
  type RelationGeometryKind,
} from './graphLayout'

const MAX_CONCURRENT = 2
const MAX_AUTO_NODES = 900
const MAX_AUTO_EDGES = 2200
const AUTO_EXPAND_VISIBLE = 3
const INITIAL_RELATION_LIMIT = 100
const TRAVERSE_LIMIT = 80

type EntityMeta = {
  id: string
  name: string
  type: string | null
  aliases: string[]
}

type RelationMeta = {
  id: string
  source: string
  target: string
  predicate: string
  valid_from: string
  valid_to: string | null
  source_label: string | null
}

type RelationGroup = {
  key: string
  source: string
  target: string
  relations: RelationMeta[]
}

function relationGroupKey(source: string, target: string): string {
  return `${source}::${target}`
}

function compareGroupRelations(a: RelationMeta, b: RelationMeta): number {
  const predicateOrder = a.predicate.localeCompare(b.predicate)
  if (predicateOrder !== 0) return predicateOrder
  return a.id < b.id ? -1 : a.id > b.id ? 1 : 0
}

function relationGroupLabels(relations: RelationMeta[]): string[] {
  const labels = [...new Set(relations.map((relation) => prettyPredicate(relation.predicate)))].sort()
  const hidden = relations.length - labels.length
  if (hidden > 0) labels.push(`+${hidden}`)
  return labels
}

type StoreState = {
  entities: Map<string, EntityMeta>
  relations: Map<string, RelationMeta>
  positions: Map<string, LayoutPoint>
  expanded: Set<string>
  queued: Set<string>
  loading: Set<string>
  failed: Set<string>
  details: Map<string, GraphEntityDetail>
}

function freshStore(): StoreState {
  return {
    entities: new Map(),
    relations: new Map(),
    positions: new Map(),
    expanded: new Set(),
    queued: new Set(),
    loading: new Set(),
    failed: new Set(),
    details: new Map(),
  }
}

function resetStore(store: StoreState): void {
  store.entities.clear()
  store.relations.clear()
  store.positions.clear()
  store.expanded.clear()
  store.queued.clear()
  store.loading.clear()
  store.failed.clear()
  store.details.clear()
}

function errorText(error: unknown, fallback: string): string {
  if (error instanceof ApiError) return error.message
  if (error instanceof Error && error.message) return error.message
  return fallback
}

function initialsOf(name: string): string {
  const parts = name.trim().split(/[\s._-]+/).filter(Boolean)
  if (parts.length >= 2) return (parts[0][0] + parts[1][0]).toUpperCase()
  return name.trim().slice(0, 2).toUpperCase() || '?'
}

function prettyPredicate(predicate: string): string {
  return predicate.replace(/_/g, ' ').trim().toLowerCase()
}

function formatDate(value: string | null | undefined): string {
  if (!value) return 'Unknown'
  const date = new Date(value)
  if (Number.isNaN(date.getTime())) return value
  return date.toLocaleDateString(undefined, { year: 'numeric', month: 'short', day: 'numeric' })
}

// ---------------- custom nodes & edges ----------------

type EntityNodeData = {
  name: string
  type: string | null
  degree: number
  loading: boolean
  selected: boolean
  connected: boolean
}

type EntityNode = Node<EntityNodeData, 'entity'>

const EntityNodeView = memo(function EntityNodeView({ data }: NodeProps<EntityNode>) {
  return (
    <div
      className={`gnode ${data.selected ? 'is-selected' : ''} ${
        data.connected ? 'is-connected' : ''
      } ${data.loading ? 'is-loading' : ''}`}
    >
      <span className="gnode-avatar" aria-hidden="true">
        {initialsOf(data.name)}
      </span>
      <span className="gnode-copy">
        <span className="gnode-name" title={data.name}>
          {data.name}
        </span>
        <span className="gnode-meta">
          {data.type
            ? data.type
            : `${data.degree} ${data.degree === 1 ? 'link' : 'links'}`}
        </span>
      </span>
      {data.loading && <Loader2 size={12} className="gnode-spin spin" aria-hidden="true" />}
      <Handle type="target" position={Position.Left} className="ghandle" />
      <Handle type="source" position={Position.Right} className="ghandle" />
    </div>
  )
})

type RelationEdgeData = {
  id: string
  labels: string[]
  selected: boolean
  related: boolean
  path: string
  labelX: number
  labelY: number
  labelVisible: boolean
}

type RelationEdge = Edge<RelationEdgeData, 'relation'>

function PredicateLabel({ labels }: { labels: string[] }) {
  if (labels.length <= 1) return <>{labels[0] ?? ''}</>
  return (
    <>
      {labels.map((label, index) => (
        <span className="predicate-chip" key={`${label}-${index}`}>
          {label}
        </span>
      ))}
    </>
  )
}

const RelationEdgeView = memo(function RelationEdgeView({
  sourceX,
  sourceY,
  targetX,
  targetY,
  data,
}: EdgeProps<RelationEdge>) {
  const [hot, setHot] = useState(false)
  const path = data?.path || `M ${sourceX},${sourceY} L ${targetX},${targetY}`
  const labelX = data?.labelX ?? (sourceX + targetX) / 2
  const labelY = data?.labelY ?? (sourceY + targetY) / 2
  const selected = Boolean(data?.selected)
  const related = Boolean(data?.related)
  const directed = selected || related
  const active = directed || hot
  const labels = data?.labels ?? []
  const grouped = labels.length > 1
  const markerId = `g-arrow-${(data?.id ?? '').replace(/[^a-zA-Z0-9_-]/g, '')}`

  return (
    <>
      {directed && (
        <defs>
          <marker
            id={markerId}
            viewBox="0 0 10 10"
            refX="9.5"
            refY="5"
            markerWidth="6.5"
            markerHeight="6.5"
            orient="auto"
          >
            <path d="M 0 0 L 10 5 L 0 10 Z" className="gedge-arrow" />
          </marker>
        </defs>
      )}
      <path
        d={path}
        className={`gedge-path ${hot ? 'is-hot' : ''}`}
      />
      {directed && (
        <>
          <path
            d={path}
            pathLength={1}
            className={`gedge-flow ${selected ? 'is-selected' : 'is-related'}`}
          />
          <path
            d={path}
            pathLength={1}
            markerEnd={`url(#${markerId})`}
            className={`gedge-particles ${selected ? 'is-selected' : 'is-related'}`}
          />
        </>
      )}
      <path
        d={path}
        className="gedge-hit"
        fill="none"
        stroke="rgba(0,0,0,0.001)"
        strokeWidth={18}
        onMouseEnter={() => setHot(true)}
        onMouseLeave={() => setHot(false)}
      />
      {data?.labelVisible !== false && (
        <EdgeLabelRenderer>
          <div
            className={`rel-label ${active ? 'is-hot' : ''} ${selected ? 'is-selected' : ''} ${
              related ? 'is-related' : ''
            } ${grouped ? 'is-group' : ''}`}
            style={{ transform: `translate(-50%, -50%) translate(${labelX}px, ${labelY}px)` }}
          >
            <PredicateLabel labels={labels} />
          </div>
        </EdgeLabelRenderer>
      )}
    </>
  )
})

const nodeTypes: NodeTypes = { entity: EntityNodeView }
const edgeTypes: EdgeTypes = { relation: RelationEdgeView }

// ---------------- data helpers ----------------

function ensureEntity(
  store: StoreState,
  id: string,
  name: string | null | undefined,
  newIds: Set<string>,
): void {
  if (!id) return
  const clean = name?.trim() ?? ''
  const existing = store.entities.get(id)
  if (existing) {
    if (clean) existing.name = clean
    return
  }
  store.entities.set(id, { id, name: clean || id, type: null, aliases: [] })
  newIds.add(id)
}

function ingestApiRelations(
  store: StoreState,
  list: GraphRelation[],
  newIds: Set<string>,
): void {
  for (const relation of list) {
    const source = relation.subject.id
    const target = relation.object.id
    if (!source || !target) continue
    ensureEntity(store, source, relation.subject.name, newIds)
    ensureEntity(store, target, relation.object.name, newIds)
    if (!store.relations.has(relation.id)) {
      store.relations.set(relation.id, {
        id: relation.id,
        source,
        target,
        predicate: relation.predicate,
        valid_from: relation.valid_from,
        valid_to: relation.valid_to,
        source_label: relation.source,
      })
    }
  }
}

function ingestPaths(
  store: StoreState,
  paths: GraphTraversePath[],
  newIds: Set<string>,
): void {
  for (const path of paths) {
    const memoryId = path.memory_id
    if (!memoryId) continue
    const fromId = path.from?.id ?? ''
    const toId = path.to?.id ?? ''
    if (!fromId || !toId) continue
    ensureEntity(store, fromId, path.from?.name, newIds)
    ensureEntity(store, toId, path.to?.name, newIds)
    // When direction is "in", `to` is the subject and `from` is the object.
    const inbound = path.direction === 'in'
    const source = inbound ? toId : fromId
    const target = inbound ? fromId : toId
    if (!store.relations.has(memoryId)) {
      store.relations.set(memoryId, {
        id: memoryId,
        source,
        target,
        predicate: path.predicate,
        valid_from: path.valid_from,
        valid_to: path.valid_to,
        source_label: path.source,
      })
    }
  }
}

function layoutNewEntities(store: StoreState, newIds: Set<string>): void {
  if (newIds.size === 0) return
  const allIds = [...store.entities.keys()]
  const edges: LayoutEdge[] = [...store.relations.values()].map((relation) => ({
    source: relation.source,
    target: relation.target,
  }))
  const placed = placeNewNodes(new Map(store.positions), allIds, edges, [...newIds])
  for (const [id, point] of placed) store.positions.set(id, point)
  for (const id of allIds) {
    if (!store.positions.has(id)) store.positions.set(id, { x: 0, y: 0 })
  }
}

// ---------------- page ----------------

export function Graph({ user }: { user: Whoami }) {
  const canRead = user.is_admin || user.permissions.includes('memories:read')
  return (
    <div className="graph-page">
      {canRead ? (
        <ReactFlowProvider>
          <GraphCanvas />
        </ReactFlowProvider>
      ) : (
        <div className="g-empty">
          <span className="g-empty-icon" aria-hidden="true">
            <CircleAlert size={20} />
          </span>
          <h2>Graph unavailable</h2>
          <p>This session does not include memories:read.</p>
        </div>
      )}
    </div>
  )
}

function GraphCanvas() {
  const { spaceParam } = useSpaces()
  const navigate = useNavigate()
  const rf = useReactFlow()
  const rfRef = useRef(rf)
  rfRef.current = rf
  const vp = useViewport()
  const aliveRef = useRef(true)
  const generationRef = useRef(0)
  const storeRef = useRef<StoreState>(freshStore())
  const wrapRef = useRef<HTMLDivElement>(null)
  const searchInputRef = useRef<HTMLInputElement>(null)

  const selectedIdRef = useRef<string | null>(null)
  const selectedGroupRef = useRef<string | null>(null)
  const focusTickRef = useRef(0)
  const focusIdRef = useRef<string | null>(null)
  const relationGeometryRef = useRef<Map<string, RelationGeometry>>(new Map())
  const relationGroupsRef = useRef<Map<string, RelationGroup>>(new Map())
  const leavingRef = useRef(false)
  const exitFocusRef = useRef<() => void>(() => {})
  const savedViewportRef = useRef<{ x: number; y: number; zoom: number } | null>(null)
  const exitTimerRef = useRef<number | null>(null)
  const returnTimerRef = useRef<number | null>(null)
  const queueRef = useRef<string[]>([])
  const activeRef = useRef(0)
  const pumpRef = useRef<() => void>(() => {})
  const fitTimerRef = useRef<number | null>(null)
  const toastTimerRef = useRef<number | null>(null)

  const [phase, setPhase] = useState<'loading' | 'ready' | 'empty' | 'error'>('loading')
  const [nodes, setNodes] = useState<EntityNode[]>([])
  const [edges, setEdges] = useState<RelationEdge[]>([])
  const [counts, setCounts] = useState({ entities: 0, relations: 0, loading: 0 })
  const [size, setSize] = useState({ w: 0, h: 0 })
  const [reloadKey, setReloadKey] = useState(0)

  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [selectedGroupKey, setSelectedGroupKey] = useState<string | null>(null)
  const [focusId, setFocusId] = useState<string | null>(null)
  const [focusTransition, setFocusTransition] = useState<'none' | 'leaving' | 'returning'>('none')
  const [detail, setDetail] = useState<GraphEntityDetail | null>(null)
  const [detailLoading, setDetailLoading] = useState(false)
  const [toast, setToast] = useState('')
  const [hasMoved, setHasMoved] = useState(false)

  const [query, setQuery] = useState('')
  const [searchResults, setSearchResults] = useState<GraphEntity[]>([])
  const [searchOpen, setSearchOpen] = useState(false)
  const [searching, setSearching] = useState(false)
  const searchSeqRef = useRef(0)

  useEffect(() => {
    aliveRef.current = true
    return () => {
      aliveRef.current = false
      if (fitTimerRef.current !== null) window.clearTimeout(fitTimerRef.current)
      if (toastTimerRef.current !== null) window.clearTimeout(toastTimerRef.current)
      if (exitTimerRef.current !== null) window.clearTimeout(exitTimerRef.current)
      if (returnTimerRef.current !== null) window.clearTimeout(returnTimerRef.current)
    }
  }, [])

  useEffect(() => {
    const element = wrapRef.current
    if (!element) return
    const update = () => setSize({ w: element.clientWidth, h: element.clientHeight })
    update()
    const observer = new ResizeObserver(update)
    observer.observe(element)
    return () => observer.disconnect()
  }, [])

  const commit = useCallback(() => {
    const store = storeRef.current
    const selectedId = selectedIdRef.current
    const selectedGroupKey = selectedGroupRef.current
    const degree = new Map<string, number>()
    for (const relation of store.relations.values()) {
      degree.set(relation.source, (degree.get(relation.source) ?? 0) + 1)
      degree.set(relation.target, (degree.get(relation.target) ?? 0) + 1)
    }

    // Focus mode (double-click): show only the focused entity, its first-level
    // neighbors and the relations between them, in a clean overlap-free ring.
    const focusedId = focusIdRef.current && store.entities.has(focusIdRef.current)
      ? focusIdRef.current
      : null
    let focusedNodes: Set<string> | null = null
    let focusedEdges: Set<string> | null = null
    let focusPositions: Map<string, LayoutPoint> | null = null
    if (focusedId) {
      const focusNeighbors = new Set<string>()
      const focusEdgeIds = new Set<string>()
      for (const [relationId, relation] of store.relations) {
        if (relation.source !== focusedId && relation.target !== focusedId) continue
        focusEdgeIds.add(relationId)
        if (relation.source !== focusedId) focusNeighbors.add(relation.source)
        if (relation.target !== focusedId) focusNeighbors.add(relation.target)
      }
      focusedNodes = new Set([focusedId, ...focusNeighbors])
      focusedEdges = focusEdgeIds
      focusPositions = layoutFocus(focusedId, [...focusNeighbors])
    }

    // Merge relations that share a directed endpoint pair into one canvas edge
    // and one label, so parallel predicates stay readable.
    const groups = new Map<string, RelationGroup>()
    for (const [id, relation] of store.relations) {
      if (focusedEdges && !focusedEdges.has(id)) continue
      if (!store.entities.has(relation.source) || !store.entities.has(relation.target)) continue
      const key = relationGroupKey(relation.source, relation.target)
      const group = groups.get(key)
      if (group) {
        group.relations.push(relation)
      } else {
        groups.set(key, {
          key,
          source: relation.source,
          target: relation.target,
          relations: [relation],
        })
      }
    }
    for (const group of groups.values()) {
      group.relations.sort(compareGroupRelations)
    }
    relationGroupsRef.current = groups

    const effectivePositions = focusPositions ?? store.positions
    const relationInputs: RelationGeometryInput[] = []
    for (const group of groups.values()) {
      let kind: RelationGeometryKind = 'normal'
      if (selectedGroupKey === group.key) kind = 'selected'
      else if (
        selectedId &&
        (group.source === selectedId || group.target === selectedId)
      ) {
        kind = 'related'
      }
      relationInputs.push({
        id: group.key,
        source: group.source,
        target: group.target,
        labels: relationGroupLabels(group.relations),
        kind,
      })
    }
    const geometry = layoutRelationGeometry(relationInputs, effectivePositions)
    relationGeometryRef.current = geometry

    const connectedNodes = new Set<string>()
    if (selectedId) {
      for (const group of groups.values()) {
        if (group.source === selectedId) connectedNodes.add(group.target)
        if (group.target === selectedId) connectedNodes.add(group.source)
      }
    } else if (selectedGroupKey) {
      const selectedGroup = groups.get(selectedGroupKey)
      if (selectedGroup) {
        connectedNodes.add(selectedGroup.source)
        connectedNodes.add(selectedGroup.target)
      }
    }

    const nextNodes: EntityNode[] = []
    for (const [id, entity] of store.entities) {
      if (focusedNodes && !focusedNodes.has(id)) continue
      const position = focusPositions?.get(id) ?? store.positions.get(id)
      if (!position) continue
      nextNodes.push({
        id,
        type: 'entity',
        position,
        measured: { width: NODE_W, height: NODE_H },
        data: {
          name: entity.name,
          type: entity.type,
          degree: degree.get(id) ?? 0,
          loading: store.loading.has(id),
          selected: selectedId === id,
          connected: selectedId !== id && connectedNodes.has(id),
        },
        draggable: false,
        selectable: false,
      })
    }
    const nextEdges: RelationEdge[] = []
    let relationCount = 0
    for (const group of groups.values()) {
      const edgeGeometry = geometry.get(group.key)
      relationCount += group.relations.length
      nextEdges.push({
        id: `rel:${group.key}`,
        source: group.source,
        target: group.target,
        type: 'relation',
        data: {
          id: group.key,
          labels: relationGroupLabels(group.relations),
          selected: selectedGroupKey === group.key,
          related:
            selectedId !== null &&
            (group.source === selectedId || group.target === selectedId),
          path: edgeGeometry?.path ?? '',
          labelX: edgeGeometry?.labelX ?? 0,
          labelY: edgeGeometry?.labelY ?? 0,
          labelVisible: edgeGeometry?.labelVisible ?? false,
        },
        selectable: false,
      })
    }
    setNodes(nextNodes)
    setEdges(nextEdges)
    setCounts({
      entities: nextNodes.length,
      relations: relationCount,
      loading: store.loading.size,
    })
  }, [])

  useEffect(() => {
    let cancelled = false
    const generation = ++generationRef.current
    const store = storeRef.current
    resetStore(store)
    queueRef.current = []
    activeRef.current = 0
    selectedIdRef.current = null
    selectedGroupRef.current = null
    focusIdRef.current = null
    savedViewportRef.current = null
    setSelectedId(null)
    setSelectedGroupKey(null)
    setFocusId(null)
    setFocusTransition('none')
    setDetail(null)
    setDetailLoading(false)
    setToast('')
    setQuery('')
    setSearchResults([])
    setSearchOpen(false)
    setPhase('loading')
    commit()

    const run = async () => {
      try {
        const response = await api.graphRelations({
          limit: INITIAL_RELATION_LIMIT,
          space_id: spaceParam,
        })
        if (cancelled || generationRef.current !== generation) return
        const newIds = new Set<string>()
        ingestApiRelations(store, response.relations, newIds)
        if (store.entities.size === 0) {
          setPhase('empty')
          commit()
          return
        }
        const edgesForLayout: LayoutEdge[] = [...store.relations.values()].map((relation) => ({
          source: relation.source,
          target: relation.target,
        }))
        store.positions = layoutInitial([...store.entities.keys()], edgesForLayout)
        commit()
        setPhase('ready')
        if (fitTimerRef.current !== null) window.clearTimeout(fitTimerRef.current)
        fitTimerRef.current = window.setTimeout(() => {
          if (cancelled) return
          const narrow = (wrapRef.current?.clientWidth ?? 1000) <= 640
          void rfRef.current.fitView({
            padding: narrow
              ? { top: 128, right: 24, bottom: 64, left: 24 }
              : { top: 60, right: 48, bottom: 48, left: 48 },
            minZoom: 0.82,
            maxZoom: 1.05,
            duration: 420,
          })
        }, 90)
      } catch (error) {
        if (cancelled || generationRef.current !== generation) return
        setPhase('error')
        setToast(errorText(error, 'Could not load the knowledge graph'))
      }
    }
    void run()
    return () => {
      cancelled = true
    }
  }, [reloadKey, commit, spaceParam])

  const runExpand = async (id: string) => {
    const store = storeRef.current
    const generation = generationRef.current
    try {
      const response = await api.graphTraverse({
        entity: { id },
        depth: 1,
        direction: 'both',
        limit: TRAVERSE_LIMIT,
        space_id: spaceParam,
      })
      if (!aliveRef.current || generationRef.current !== generation) return
      const newIds = new Set<string>()
      ingestPaths(store, response.paths, newIds)
      if (newIds.size > 0) layoutNewEntities(store, newIds)
      store.expanded.add(id)
      store.failed.delete(id)
    } catch (error) {
      if (!aliveRef.current || generationRef.current !== generation) return
      store.failed.add(id)
      setToast(errorText(error, 'Could not load connections'))
      if (toastTimerRef.current !== null) window.clearTimeout(toastTimerRef.current)
      toastTimerRef.current = window.setTimeout(() => setToast(''), 5000)
    } finally {
      if (generationRef.current === generation) {
        store.loading.delete(id)
        if (aliveRef.current) commit()
      }
    }
  }

  const enqueueExpand = (id: string) => {
    const store = storeRef.current
    if (
      !store.entities.has(id) ||
      store.expanded.has(id) ||
      store.loading.has(id) ||
      store.queued.has(id)
    ) {
      return
    }
    store.queued.add(id)
    queueRef.current.push(id)
    pumpRef.current()
  }

  pumpRef.current = () => {
    const store = storeRef.current
    while (activeRef.current < MAX_CONCURRENT && queueRef.current.length > 0) {
      const id = queueRef.current.shift()!
      store.queued.delete(id)
      if (!store.entities.has(id) || store.expanded.has(id) || store.loading.has(id)) continue
      store.loading.add(id)
      activeRef.current += 1
      commit()
      void runExpand(id).finally(() => {
        activeRef.current = Math.max(0, activeRef.current - 1)
        if (aliveRef.current) pumpRef.current()
      })
    }
  }

  const runAutoExpand = (maxCount: number) => {
    const store = storeRef.current
    if (store.entities.size === 0) return
    if (store.entities.size >= MAX_AUTO_NODES || store.relations.size >= MAX_AUTO_EDGES) return
    const rect = wrapRef.current?.getBoundingClientRect()
    if (!rect || rect.width === 0 || rect.height === 0) return
    const view = rfRef.current.getViewport()
    if (!view.zoom) return
    const margin = Math.min(96, Math.max(24, rect.width * 0.12))
    const left = (-view.x + margin) / view.zoom
    const right = (-view.x + rect.width - margin) / view.zoom
    const top = (-view.y + margin) / view.zoom
    const bottom = (-view.y + rect.height - margin) / view.zoom
    if (left >= right || top >= bottom) return
    const cx = (left + right) / 2
    const cy = (top + bottom) / 2
    const candidates: Array<{ id: string; distance: number }> = []
    for (const [id, point] of store.positions) {
      if (
        store.expanded.has(id) ||
        store.loading.has(id) ||
        store.queued.has(id) ||
        store.failed.has(id)
      ) {
        continue
      }
      const x = point.x + NODE_W / 2
      const y = point.y + NODE_H / 2
      if (x < left || x > right || y < top || y > bottom) continue
      candidates.push({ id, distance: (x - cx) ** 2 + (y - cy) ** 2 })
    }
    candidates.sort((a, b) => a.distance - b.distance)
    for (const candidate of candidates.slice(0, maxCount)) {
      enqueueExpand(candidate.id)
    }
  }

  // Viewport-driven loading: when panning/zooming settles, fill in visible entities.
  useEffect(() => {
    if (phase !== 'ready' || size.w === 0 || size.h === 0) return
    const timer = window.setTimeout(() => runAutoExpand(AUTO_EXPAND_VISIBLE), 160)
    return () => window.clearTimeout(timer)
    // runAutoExpand reads refs for live graph state.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [vp.x, vp.y, vp.zoom, size.w, size.h, phase])

  // Let the navigation hint retire on its own if the user just watches the graph.
  useEffect(() => {
    if (phase !== 'ready' || hasMoved) return
    const timer = window.setTimeout(() => setHasMoved(true), 5000)
    return () => window.clearTimeout(timer)
  }, [phase, hasMoved])

  useEffect(() => {
    const term = query.trim()
    if (!term) {
      searchSeqRef.current += 1
      setSearchResults([])
      setSearchOpen(false)
      setSearching(false)
      return
    }
    const seq = ++searchSeqRef.current
    setSearching(true)
    const timer = window.setTimeout(async () => {
      try {
        const [lexical, semantic] = await Promise.allSettled([
          api.graphEntities({
            q: term,
            limit: 8,
            space_id: spaceParam,
          }),
          api.graphEntities({
            q: term,
            limit: 8,
            space_id: spaceParam,
            semantic: 'true',
          }),
        ])
        if (!aliveRef.current || searchSeqRef.current !== seq) return
        if (lexical.status === 'rejected' && semantic.status === 'rejected') {
          setSearchResults([])
          setSearchOpen(true)
          return
        }
        const merged: GraphEntity[] = []
        const seen = new Set<string>()
        for (const result of [lexical, semantic]) {
          if (result.status !== 'fulfilled') continue
          for (const entity of result.value.entities) {
            if (seen.has(entity.id)) continue
            seen.add(entity.id)
            merged.push(entity)
          }
        }
        setSearchResults(merged.slice(0, 8))
        setSearchOpen(true)
      } finally {
        if (aliveRef.current && searchSeqRef.current === seq) setSearching(false)
      }
    }, 200)
    return () => window.clearTimeout(timer)
  }, [query, spaceParam])

  const clearSelection = useCallback(() => {
    if (!selectedIdRef.current && !selectedGroupRef.current) return
    selectedIdRef.current = null
    selectedGroupRef.current = null
    focusTickRef.current += 1
    setSelectedId(null)
    setSelectedGroupKey(null)
    setDetail(null)
    setDetailLoading(false)
    commit()
  }, [commit])

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const target = event.target as HTMLElement | null
      const typing =
        target?.tagName === 'INPUT' ||
        target?.tagName === 'TEXTAREA' ||
        target?.tagName === 'SELECT' ||
        target?.isContentEditable === true
      if (event.key === 'Escape') {
        if (searchOpen) {
          setSearchOpen(false)
          searchInputRef.current?.blur()
        } else if (focusIdRef.current) {
          exitFocusRef.current()
        } else {
          clearSelection()
        }
        return
      }
      const commandK = (event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k'
      if (commandK || (event.key === '/' && !typing)) {
        event.preventDefault()
        searchInputRef.current?.focus()
        searchInputRef.current?.select()
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [searchOpen, clearSelection])

  const openEntity = async (id: string) => {
    const store = storeRef.current
    if (!store.entities.has(id)) return
    selectedIdRef.current = id
    selectedGroupRef.current = null
    focusTickRef.current += 1
    setSelectedId(id)
    setSelectedGroupKey(null)
    store.failed.delete(id)
    commit()
    enqueueExpand(id)

    const cached = store.details.get(id)
    if (cached) {
      setDetail(cached)
      setDetailLoading(false)
      return
    }
    setDetail(null)
    setDetailLoading(true)
    const generation = generationRef.current
    try {
      const entityDetail = await api.graphEntity(id, {
        limit: 50,
        space_id: spaceParam,
      })
      if (!aliveRef.current || generationRef.current !== generation) return
      store.details.set(id, entityDetail)
      const existing = store.entities.get(id)
      if (existing) {
        existing.type = entityDetail.type
        existing.aliases = entityDetail.aliases
        if (entityDetail.display_name || entityDetail.canonical_name) {
          existing.name = entityDetail.display_name || entityDetail.canonical_name
        }
      }
      const newIds = new Set<string>()
      ingestApiRelations(store, entityDetail.relations, newIds)
      if (newIds.size > 0) layoutNewEntities(store, newIds)
      if (selectedIdRef.current === id) setDetail(entityDetail)
      commit()
    } catch {
      // Details are a progressive enhancement; the node and traversal still work.
    } finally {
      if (aliveRef.current && selectedIdRef.current === id) setDetailLoading(false)
    }
  }

  const chooseEntity = (entity: GraphEntity) => {
    if (phase === 'loading') return
    const store = storeRef.current
    if (focusIdRef.current) {
      focusIdRef.current = null
      savedViewportRef.current = null
      leavingRef.current = false
      setFocusId(null)
      setFocusTransition('none')
    }
    const newIds = new Set<string>()
    const name = entity.display_name || entity.canonical_name || entity.id
    const existing = store.entities.get(entity.id)
    if (existing) {
      existing.name = name
      existing.type = entity.type
      existing.aliases = entity.aliases
      if (!store.positions.has(entity.id)) newIds.add(entity.id)
    } else {
      store.entities.set(entity.id, {
        id: entity.id,
        name,
        type: entity.type,
        aliases: entity.aliases,
      })
      newIds.add(entity.id)
    }
    if (newIds.size > 0) layoutNewEntities(store, newIds)
    if (phase === 'empty' || phase === 'error') setPhase('ready')
    searchSeqRef.current += 1
    setQuery('')
    setSearchResults([])
    setSearchOpen(false)
    setSearching(false)
    commit()
    void openEntity(entity.id)
    const point = store.positions.get(entity.id)
    if (point) {
      const x = point.x + NODE_W / 2
      const y = point.y + NODE_H / 2
      window.setTimeout(() => {
        if (!aliveRef.current) return
        const currentZoom = rfRef.current.getZoom()
        void rfRef.current.setCenter(x, y, {
          zoom: Math.max(currentZoom, 0.95),
          duration: 450,
        })
      }, 50)
    }
    searchInputRef.current?.blur()
  }

  const selectEdge = (edge: RelationEdge) => {
    const groupKey = edge.data?.id
    if (!groupKey) return
    selectedIdRef.current = null
    selectedGroupRef.current = groupKey
    focusTickRef.current += 1
    setSelectedId(null)
    setSelectedGroupKey(groupKey)
    setDetail(null)
    setDetailLoading(false)
    commit()
  }

  const enterFocus = (id: string) => {
    const store = storeRef.current
    if (!store.entities.has(id) || focusIdRef.current === id) return
    if (exitTimerRef.current !== null) window.clearTimeout(exitTimerRef.current)
    if (returnTimerRef.current !== null) window.clearTimeout(returnTimerRef.current)
    leavingRef.current = false
    if (!focusIdRef.current) savedViewportRef.current = rfRef.current.getViewport()
    const alreadySelected = selectedIdRef.current === id
    focusIdRef.current = id
    setFocusId(id)
    setFocusTransition('none')
    selectedIdRef.current = id
    selectedGroupRef.current = null
    focusTickRef.current += 1
    setSelectedId(id)
    setSelectedGroupKey(null)
    store.failed.delete(id)
    commit()
    if (alreadySelected) enqueueExpand(id)
    else void openEntity(id)
    if (fitTimerRef.current !== null) window.clearTimeout(fitTimerRef.current)
    fitTimerRef.current = window.setTimeout(() => {
      if (!aliveRef.current) return
      const narrow = (wrapRef.current?.clientWidth ?? 1000) <= 640
      void rfRef.current.fitView({
        padding: narrow
          ? { top: 160, right: 20, bottom: 84, left: 20 }
          : { top: 78, right: 72, bottom: 72, left: 72 },
        maxZoom: 1.2,
        minZoom: 0.55,
        duration: 520,
      })
    }, 90)
  }

  const exitFocus = () => {
    if (!focusIdRef.current || leavingRef.current) return
    leavingRef.current = true
    setFocusTransition('leaving')
    if (exitTimerRef.current !== null) window.clearTimeout(exitTimerRef.current)
    exitTimerRef.current = window.setTimeout(() => {
      if (!aliveRef.current) return
      const saved = savedViewportRef.current
      savedViewportRef.current = null
      focusIdRef.current = null
      leavingRef.current = false
      selectedIdRef.current = null
      selectedGroupRef.current = null
      focusTickRef.current += 1
      setFocusId(null)
      setSelectedId(null)
      setSelectedGroupKey(null)
      setDetail(null)
      setDetailLoading(false)
      commit()
      setFocusTransition('returning')
      if (returnTimerRef.current !== null) window.clearTimeout(returnTimerRef.current)
      returnTimerRef.current = window.setTimeout(() => {
        if (aliveRef.current) setFocusTransition('none')
      }, 360)
      if (saved) {
        window.setTimeout(() => {
          if (aliveRef.current) void rfRef.current.setViewport(saved, { duration: 420 })
        }, 30)
      }
    }, 150)
  }
  exitFocusRef.current = exitFocus

  const handlePaneClick = () => {
    setSearchOpen(false)
    if (focusIdRef.current) {
      exitFocus()
      return
    }
    clearSelection()
  }

  const zoomBy = (direction: 'in' | 'out') => {
    if (direction === 'in') void rfRef.current.zoomIn({ duration: 180 })
    else void rfRef.current.zoomOut({ duration: 180 })
  }

  const fitGraph = () => {
    void rfRef.current.fitView({ padding: 40, minZoom: 0.34, maxZoom: 1.05, duration: 320 })
  }

  const store = storeRef.current
  const selectedEntity = selectedId ? store.entities.get(selectedId) : undefined
  const selectedGroup = selectedGroupKey
    ? relationGroupsRef.current.get(selectedGroupKey)
    : undefined
  const relationGeometry = relationGeometryRef.current
  const focusLabels: Array<{
    group: RelationGroup
    labels: string[]
    point: { x: number; y: number }
    kind: 'selected' | 'related'
  }> = []
  if (selectedEntity) {
    for (const group of relationGroupsRef.current.values()) {
      if (group.source !== selectedEntity.id && group.target !== selectedEntity.id) continue
      const geometry = relationGeometry.get(group.key)
      if (!geometry?.labelVisible) continue
      focusLabels.push({
        group,
        labels: relationGroupLabels(group.relations),
        point: { x: geometry.labelX, y: geometry.labelY },
        kind: 'related',
      })
    }
  } else if (selectedGroup) {
    const geometry = relationGeometry.get(selectedGroup.key)
    if (geometry?.labelVisible) {
      focusLabels.push({
        group: selectedGroup,
        labels: relationGroupLabels(selectedGroup.relations),
        point: { x: geometry.labelX, y: geometry.labelY },
        kind: 'selected',
      })
    }
  }
  const focusTick = focusTickRef.current
  const selectedEntityLinks = selectedEntity
    ? [...store.relations.values()].filter(
        (relation) =>
          relation.source === selectedEntity.id || relation.target === selectedEntity.id,
      ).length
    : 0
  const lod = vp.zoom < 0.56 ? 'far' : 'near'
  const zoomPercent = Math.round(vp.zoom * 100)
  const focusedEntity = focusId ? store.entities.get(focusId) : undefined

  return (
    <div
      ref={wrapRef}
      className={`graph-canvas ${focusId ? 'is-focus' : ''} ${
        focusTransition === 'leaving' ? 'is-leaving-focus' : ''
      } ${focusTransition === 'returning' ? 'is-returning' : ''}`}
      data-zoom={lod}
      onPointerDown={() => setHasMoved(true)}
      onWheel={() => setHasMoved(true)}
      aria-label="Knowledge graph canvas"
    >
      <ReactFlow
        nodes={nodes}
        edges={edges}
        nodeTypes={nodeTypes}
        edgeTypes={edgeTypes}
        onNodeClick={(_, node) => {
          void openEntity(node.id)
        }}
        onNodeDoubleClick={(_, node) => enterFocus(node.id)}
        onEdgeClick={(_, edge) => selectEdge(edge as RelationEdge)}
        onPaneClick={handlePaneClick}
        minZoom={0.2}
        maxZoom={1.8}
        panOnDrag={true}
        panOnScroll={true}
        panOnScrollMode={PanOnScrollMode.Free}
        panOnScrollSpeed={0.9}
        zoomOnScroll={false}
        zoomOnPinch={true}
        zoomOnDoubleClick={false}
        nodesDraggable={false}
        nodesConnectable={false}
        elementsSelectable={false}
        nodesFocusable={false}
        edgesFocusable={false}
        preventScrolling={true}
        onlyRenderVisibleElements={true}
        proOptions={{ hideAttribution: true }}
      >
        <Background
          variant={BackgroundVariant.Dots}
          gap={26}
          size={1.4}
          color="var(--line-strong)"
          bgColor="transparent"
        />
        <ViewportPortal>
          {focusLabels.map(({ group, labels, point, kind }) => (
            <div
              key={`focus-label-${kind}-${group.key}-${focusTick}`}
              className={`rel-focus ${kind === 'selected' ? 'is-selected' : 'is-related'}`}
              style={{ transform: `translate(${point.x}px, ${point.y}px)` }}
            >
              <span className={`predicate ${labels.length > 1 ? 'is-group' : ''}`}>
                <PredicateLabel labels={labels} />
              </span>
            </div>
          ))}
        </ViewportPortal>
      </ReactFlow>

      {phase === 'loading' && (
        <div className="g-loading" role="status">
          <Loader2 size={15} className="spin" aria-hidden="true" />
          <span>Loading graph</span>
        </div>
      )}

      {phase === 'empty' && (
        <div className="g-empty" role="status">
          <span className="g-empty-icon" aria-hidden="true">
            <Network size={22} />
          </span>
          <h2>No connections yet</h2>
          <p>Add relations and they will appear here. Find an entity above to start exploring.</p>
        </div>
      )}

      {phase === 'error' && (
        <div className="g-empty" role="alert">
          <span className="g-empty-icon" aria-hidden="true">
            <CircleAlert size={20} />
          </span>
          <h2>Could not load the graph</h2>
          <p>{toast || 'Try again in a moment.'}</p>
          <button
            type="button"
            className="btn primary g-retry"
            onClick={() => setReloadKey((key) => key + 1)}
          >
            <RotateCcw size={12} aria-hidden="true" /> Retry
          </button>
        </div>
      )}

      <div className="g-search-wrap nowheel">
        <div className="g-search">
          {searching ? (
            <Loader2 size={15} className="spin" aria-hidden="true" />
          ) : (
            <SearchIcon size={15} aria-hidden="true" />
          )}
          <input
            ref={searchInputRef}
            type="search"
            value={query}
            onChange={(event: ChangeEvent<HTMLInputElement>) => setQuery(event.target.value)}
            onFocus={() => {
              if (query.trim() && searchResults.length > 0) setSearchOpen(true)
            }}
            onKeyDown={(event) => {
              if (event.key === 'Enter' && searchResults[0]) {
                event.preventDefault()
                chooseEntity(searchResults[0])
              }
            }}
            placeholder="Find an entity"
            aria-label="Find an entity in the knowledge graph"
            autoComplete="off"
            spellCheck={false}
          />
          {query && (
            <button
              type="button"
              className="g-icon-btn"
              aria-label="Clear search"
              onClick={() => {
                searchSeqRef.current += 1
                setQuery('')
                setSearchResults([])
                setSearchOpen(false)
                setSearching(false)
                searchInputRef.current?.focus()
              }}
            >
              <X size={14} aria-hidden="true" />
            </button>
          )}
        </div>
        {searchOpen && query.trim() !== '' && phase !== 'loading' && (
          <div className="g-results" role="listbox" aria-label="Entity results">
            {searchResults.length === 0 ? (
              <div className="g-results-empty">{searching ? 'Searching' : 'No entities found'}</div>
            ) : (
              searchResults.map((entity) => {
                const label = entity.display_name || entity.canonical_name
                return (
                  <button
                    key={entity.id}
                    type="button"
                    role="option"
                    aria-selected={false}
                    className="g-result"
                    onClick={() => chooseEntity(entity)}
                  >
                    <span className="g-result-avatar" aria-hidden="true">
                      {initialsOf(label)}
                    </span>
                    <span className="g-result-copy">
                      <b>{label}</b>
                      <span>
                        {entity.type || 'entity'}
                        {entity.aliases.length > 0
                          ? ` · ${entity.aliases.slice(0, 2).join(', ')}`
                          : ''}
                      </span>
                    </span>
                  </button>
                )
              })
            )}
          </div>
        )}
      </div>

      {phase === 'ready' && (
        <div className="g-stats" role="status" aria-live="polite">
          {counts.loading > 0 && (
            <Loader2 size={12} className="spin" aria-hidden="true" />
          )}
          <span>
            <b>{counts.entities}</b> entities
          </span>
          <span className="g-stats-sep" aria-hidden="true" />
          <span>
            <b>{counts.relations}</b> relations
          </span>
        </div>
      )}

      {phase === 'ready' && !hasMoved && !focusId && (
        <div className="g-hint" aria-hidden="true">
          Drag to pan · Scroll to move · Pinch to zoom
        </div>
      )}

      {focusId && phase === 'ready' && (
        <div className="g-focus-pill" role="status">
          <span>
            Focused · <b>{focusedEntity?.name ?? 'Entity'}</b>
          </span>
          <span className="g-stats-sep" aria-hidden="true" />
          <span>Click outside to exit</span>
        </div>
      )}

      {phase === 'ready' && (
        <div className="g-zoom nowheel" role="group" aria-label="Canvas controls">
          <button
            type="button"
            aria-label="Zoom out"
            title="Zoom out"
            onClick={() => zoomBy('out')}
          >
            <Minus size={15} aria-hidden="true" />
          </button>
          <span className="g-zoom-val" aria-live="off">
            {zoomPercent}%
          </span>
          <button
            type="button"
            aria-label="Zoom in"
            title="Zoom in"
            onClick={() => zoomBy('in')}
          >
            <Plus size={15} aria-hidden="true" />
          </button>
          <span className="g-zoom-sep" aria-hidden="true" />
          <button
            type="button"
            aria-label="Fit graph to view"
            title="Fit graph to view"
            onClick={fitGraph}
          >
            <Maximize2 size={14} aria-hidden="true" />
          </button>
        </div>
      )}

      {toast && phase === 'ready' && (
        <div className="g-toast" role="status">
          <CircleAlert size={13} aria-hidden="true" />
          <span>{toast}</span>
        </div>
      )}

      {selectedEntity && !focusId && phase !== 'loading' && (
        <aside className="g-inspector nowheel" aria-label="Selected entity">
          <button
            type="button"
            className="g-inspector-close"
            aria-label="Close details"
            onClick={clearSelection}
          >
            <X size={14} aria-hidden="true" />
          </button>
          <div className="g-inspector-head">
            <span className="gnode-avatar gnode-avatar-lg" aria-hidden="true">
              {initialsOf(selectedEntity.name)}
            </span>
            <div className="g-inspector-title">
              <span className="g-eyebrow">{selectedEntity.type || 'Entity'}</span>
              <h2>{selectedEntity.name}</h2>
            </div>
          </div>
          {detailLoading && (
            <div className="g-inspector-loading">
              <Loader2 size={12} className="spin" aria-hidden="true" /> Loading details
            </div>
          )}
          <dl className="g-meta">
            <dt>Connections</dt>
            <dd>{selectedEntityLinks}</dd>
            {selectedEntity.aliases.length > 0 && (
              <>
                <dt>Aliases</dt>
                <dd>{selectedEntity.aliases.join(', ')}</dd>
              </>
            )}
            {detail?.canonical_name &&
              detail.canonical_name !== selectedEntity.name && (
                <>
                  <dt>Canonical</dt>
                  <dd>{detail.canonical_name}</dd>
                </>
              )}
          </dl>
          <button
            type="button"
            className="btn ghost g-inspector-cta"
            onClick={() => navigate(`/?q=${encodeURIComponent(selectedEntity.name)}`)}
          >
            <SearchIcon size={12} aria-hidden="true" /> View in search
          </button>
        </aside>
      )}

      {selectedGroup && !selectedEntity && !focusId && phase !== 'loading' && (
        <aside
          className="g-inspector nowheel"
          aria-label={selectedGroup.relations.length > 1 ? 'Selected relations' : 'Selected relation'}
        >
          <button
            type="button"
            className="g-inspector-close"
            aria-label="Close details"
            onClick={clearSelection}
          >
            <X size={14} aria-hidden="true" />
          </button>
          <span className="g-eyebrow">
            {selectedGroup.relations.length > 1
              ? `${selectedGroup.relations.length} relations`
              : 'Relation'}
          </span>
          {selectedGroup.relations.length === 1 ? (
            <div className="g-rel-predicate">
              <span className="predicate">
                {prettyPredicate(selectedGroup.relations[0].predicate)}
              </span>
            </div>
          ) : (
            <div className="g-rel-bundle">
              {selectedGroup.relations.map((relation) => (
                <div className="g-rel-bundle-row" key={relation.id}>
                  <span className="predicate-chip">{prettyPredicate(relation.predicate)}</span>
                  <span className="g-rel-bundle-meta">
                    {formatDate(relation.valid_from)}
                    {relation.valid_to ? ` to ${formatDate(relation.valid_to)}` : ''}
                    {relation.source_label ? ` · ${relation.source_label}` : ''}
                  </span>
                </div>
              ))}
            </div>
          )}
          <div className="g-rel-endpoints">
            <button
              type="button"
              onClick={() => {
                void openEntity(selectedGroup.source)
              }}
            >
              {store.entities.get(selectedGroup.source)?.name ?? selectedGroup.source}
            </button>
            <ArrowUpRight size={13} aria-hidden="true" />
            <button
              type="button"
              onClick={() => {
                void openEntity(selectedGroup.target)
              }}
            >
              {store.entities.get(selectedGroup.target)?.name ?? selectedGroup.target}
            </button>
          </div>
          {selectedGroup.relations.length === 1 && (
            <dl className="g-meta">
              <dt>Valid from</dt>
              <dd>{formatDate(selectedGroup.relations[0].valid_from)}</dd>
              {selectedGroup.relations[0].valid_to && (
                <>
                  <dt>Valid to</dt>
                  <dd>{formatDate(selectedGroup.relations[0].valid_to)}</dd>
                </>
              )}
              {selectedGroup.relations[0].source_label && (
                <>
                  <dt>Source</dt>
                  <dd>{selectedGroup.relations[0].source_label}</dd>
                </>
              )}
            </dl>
          )}
        </aside>
      )}
    </div>
  )
}
