// Deterministic layout helpers for the knowledge graph canvas.
// Positions are top-left coordinates in React Flow space.

export const NODE_W = 208
export const NODE_H = 56

const IDEAL_EDGE = 310
const MIN_GAP = 252
const RING_STEP = 300
const NODE_CLEARANCE = 32
const LABEL_GAP = 8
const EDGE_NODE_PAD = 10

export type LayoutPoint = { x: number; y: number }
export type LayoutEdge = { source: string; target: string }

type Center = { x: number; y: number }

type Box = { id?: string; x: number; y: number; w: number; h: number }

export type RelationGeometryKind = 'normal' | 'related' | 'selected'

export type RelationGeometryInput = {
  id: string
  source: string
  target: string
  labels: string[]
  kind: RelationGeometryKind
}

export type RelationGeometry = {
  path: string
  labelX: number
  labelY: number
  labelVisible: boolean
}

function hashString(value: string): number {
  let h = 2166136261
  for (let i = 0; i < value.length; i++) {
    h ^= value.charCodeAt(i)
    h = Math.imul(h, 16777619)
  }
  return h >>> 0
}

function toCenter(point: LayoutPoint): Center {
  return { x: point.x + NODE_W / 2, y: point.y + NODE_H / 2 }
}

function toTopLeft(center: Center): LayoutPoint {
  return { x: center.x - NODE_W / 2, y: center.y - NODE_H / 2 }
}

/** Push nodes apart until their cards no longer overlap, keeping the existing order. */
function resolveNodeOverlaps(
  ids: string[],
  centers: Map<string, Center>,
  movable: Set<string>,
  clearance = NODE_CLEARANCE,
): void {
  if (ids.length < 2) return
  const minDx = NODE_W + clearance
  const minDy = NODE_H + clearance
  for (let iter = 0; iter < 220; iter++) {
    let moved = false
    for (let i = 0; i < ids.length; i++) {
      const a = ids[i]
      const ca = centers.get(a)
      if (!ca) continue
      const aMovable = movable.has(a)
      for (let j = i + 1; j < ids.length; j++) {
        const b = ids[j]
        const bMovable = movable.has(b)
        if (!aMovable && !bMovable) continue
        const cb = centers.get(b)
        if (!cb) continue
        const dx = cb.x - ca.x
        const dy = cb.y - ca.y
        const overlapX = minDx - Math.abs(dx)
        const overlapY = minDy - Math.abs(dy)
        if (overlapX <= 0 || overlapY <= 0) continue
        moved = true
        const dirX = dx >= 0 ? 1 : -1
        const dirY = dy >= 0 ? 1 : -1
        if (overlapX <= overlapY) {
          const push = overlapX + 0.5
          if (aMovable && bMovable) {
            ca.x -= dirX * push * 0.5
            cb.x += dirX * push * 0.5
          } else if (aMovable) {
            ca.x -= dirX * push
          } else {
            cb.x += dirX * push
          }
        } else {
          const push = overlapY + 0.5
          if (aMovable && bMovable) {
            ca.y -= dirY * push * 0.5
            cb.y += dirY * push * 0.5
          } else if (aMovable) {
            ca.y -= dirY * push
          } else {
            cb.y += dirY * push
          }
        }
      }
    }
    if (!moved) break
  }
}

function buildAdjacency(
  ids: string[],
  edges: LayoutEdge[],
): { adj: Map<string, string[]>; valid: LayoutEdge[] } {
  const known = new Set(ids)
  const adj = new Map<string, string[]>()
  for (const id of ids) adj.set(id, [])
  const seen = new Set<string>()
  const valid: LayoutEdge[] = []
  for (const edge of edges) {
    if (edge.source === edge.target) continue
    if (!known.has(edge.source) || !known.has(edge.target)) continue
    const key = edge.source < edge.target ? `${edge.source}|${edge.target}` : `${edge.target}|${edge.source}`
    if (seen.has(key)) continue
    seen.add(key)
    adj.get(edge.source)!.push(edge.target)
    adj.get(edge.target)!.push(edge.source)
    valid.push(edge)
  }
  return { adj, valid }
}

function connectedComponents(ids: string[], adj: Map<string, string[]>): string[][] {
  const seen = new Set<string>()
  const components: string[][] = []
  for (const id of ids) {
    if (seen.has(id)) continue
    const comp: string[] = []
    const stack = [id]
    seen.add(id)
    while (stack.length > 0) {
      const current = stack.pop()!
      comp.push(current)
      for (const next of adj.get(current) ?? []) {
        if (seen.has(next)) continue
        seen.add(next)
        stack.push(next)
      }
    }
    components.push(comp)
  }
  return components
}

function relaxComponent(
  comp: string[],
  adj: Map<string, string[]>,
  centers: Map<string, Center>,
): void {
  if (comp.length < 2) return
  const velocity = new Map<string, Center>()
  for (const id of comp) velocity.set(id, { x: 0, y: 0 })
  const compSet = new Set(comp)
  const links: Array<[string, string]> = []
  for (const id of comp) {
    for (const next of adj.get(id) ?? []) {
      if (id < next && compSet.has(next)) links.push([id, next])
    }
  }

  for (let iter = 0; iter < 160; iter++) {
    for (const id of comp) {
      const v = velocity.get(id)!
      v.x *= 0.78
      v.y *= 0.78
    }

    for (let i = 0; i < comp.length; i++) {
      const a = comp[i]
      const ca = centers.get(a)!
      for (let j = i + 1; j < comp.length; j++) {
        const b = comp[j]
        const cb = centers.get(b)!
        let dx = cb.x - ca.x
        let dy = cb.y - ca.y
        let dist = Math.hypot(dx, dy)
        if (dist < 0.01) {
          const angle = ((hashString(a + b) % 360) * Math.PI) / 180
          dx = Math.cos(angle)
          dy = Math.sin(angle)
          dist = 1
        }
        if (dist < MIN_GAP) {
          const push = ((MIN_GAP - dist) / dist) * 0.11
          const fx = dx * push
          const fy = dy * push
          const va = velocity.get(a)!
          const vb = velocity.get(b)!
          va.x -= fx
          va.y -= fy
          vb.x += fx
          vb.y += fy
        }
      }
    }

    for (const [a, b] of links) {
      const ca = centers.get(a)!
      const cb = centers.get(b)!
      const dx = cb.x - ca.x
      const dy = cb.y - ca.y
      const dist = Math.hypot(dx, dy) || 1
      const pull = ((dist - IDEAL_EDGE) / dist) * 0.016
      const fx = dx * pull
      const fy = dy * pull
      const va = velocity.get(a)!
      const vb = velocity.get(b)!
      va.x += fx
      va.y += fy
      vb.x -= fx
      vb.y -= fy
    }

    for (const id of comp) {
      const v = velocity.get(id)!
      const c = centers.get(id)!
      c.x += Math.max(-48, Math.min(48, v.x))
      c.y += Math.max(-48, Math.min(48, v.y))
    }
  }

  // Remove any remaining card overlaps after the force pass.
  resolveNodeOverlaps(comp, centers, new Set(comp))

  // Re-center the component around its centroid.
  let sumX = 0
  let sumY = 0
  for (const id of comp) {
    const c = centers.get(id)!
    sumX += c.x
    sumY += c.y
  }
  const cx = sumX / comp.length
  const cy = sumY / comp.length
  for (const id of comp) {
    const c = centers.get(id)!
    c.x -= cx
    c.y -= cy
  }
}

function layoutComponent(comp: string[], adj: Map<string, string[]>): Map<string, LayoutPoint> {
  const centers = new Map<string, Center>()
  if (comp.length === 1) {
    centers.set(comp[0], { x: 0, y: 0 })
  } else {
    let root = comp[0]
    let bestDegree = -1
    for (const id of comp) {
      const degree = adj.get(id)?.length ?? 0
      if (degree > bestDegree) {
        bestDegree = degree
        root = id
      }
    }
    const depth = new Map<string, number>([[root, 0]])
    const levels = new Map<number, string[]>([[0, [root]]])
    centers.set(root, { x: 0, y: 0 })
    const queue = [root]
    while (queue.length > 0) {
      const current = queue.shift()!
      const d = depth.get(current)!
      for (const next of adj.get(current) ?? []) {
        if (depth.has(next)) continue
        depth.set(next, d + 1)
        if (!levels.has(d + 1)) levels.set(d + 1, [])
        levels.get(d + 1)!.push(next)
        queue.push(next)
      }
    }
    for (const id of comp) {
      if (!depth.has(id)) {
        depth.set(id, 1)
        levels.get(1)!.push(id)
      }
    }
    const maxDepth = Math.max(...depth.values())
    for (let d = 1; d <= maxDepth; d++) {
      const level = levels.get(d) ?? []
      if (level.length === 0) continue
      const circumferenceRadius = (level.length * MIN_GAP) / (2 * Math.PI)
      const radius = Math.max(RING_STEP * d, circumferenceRadius)
      const offset = d * 0.55 - Math.PI / 2
      level.forEach((id, index) => {
        const angle = offset + (index / level.length) * Math.PI * 2
        centers.set(id, {
          x: Math.cos(angle) * radius,
          y: Math.sin(angle) * radius,
        })
      })
    }
    relaxComponent(comp, adj, centers)
  }

  const out = new Map<string, LayoutPoint>()
  for (const [id, center] of centers) out.set(id, toTopLeft(center))
  return out
}

export function layoutInitial(ids: string[], edges: LayoutEdge[]): Map<string, LayoutPoint> {
  const unique = [...new Set(ids)]
  if (unique.length === 0) return new Map()
  const { adj } = buildAdjacency(unique, edges)
  const components = connectedComponents(unique, adj)
  const result = new Map<string, LayoutPoint>()

  // Pack components side by side in a loose grid so disconnected clusters stay readable.
  let cursorX = 0
  let rowY = 0
  let rowHeight = 0
  const maxRowWidth = 2600
  for (const comp of components) {
    const placed = layoutComponent(comp, adj)
    let minX = Infinity
    let maxX = -Infinity
    let minY = Infinity
    let maxY = -Infinity
    for (const point of placed.values()) {
      minX = Math.min(minX, point.x)
      maxX = Math.max(maxX, point.x + NODE_W)
      minY = Math.min(minY, point.y)
      maxY = Math.max(maxY, point.y + NODE_H)
    }
    const width = maxX - minX
    const height = maxY - minY
    if (cursorX > 0 && cursorX + width > maxRowWidth) {
      cursorX = 0
      rowY += rowHeight + 260
      rowHeight = 0
    }
    for (const [id, point] of placed) {
      result.set(id, {
        x: cursorX - minX + point.x,
        y: rowY - (minY + maxY) / 2 + point.y,
      })
    }
    cursorX += width + 280
    rowHeight = Math.max(rowHeight, height)
  }
  return result
}

function findSpot(
  origin: Center,
  placedCenters: Center[],
  seed: string,
  preferredAngle: number | null,
): Center {
  if (placedCenters.length === 0) return { x: origin.x, y: origin.y }
  const base = preferredAngle ?? ((hashString(seed) % 3600) / 3600) * Math.PI * 2
  const angles = 20
  const radii = [IDEAL_EDGE, IDEAL_EDGE + 55, IDEAL_EDGE + 115]
  let best: Center = { x: origin.x + IDEAL_EDGE, y: origin.y }
  let bestScore = -Infinity
  for (const radius of radii) {
    for (let i = 0; i < angles; i++) {
      const angle = base + (i / angles) * Math.PI * 2
      const candidate = {
        x: origin.x + Math.cos(angle) * radius,
        y: origin.y + Math.sin(angle) * radius,
      }
      let minDist = Infinity
      for (const other of placedCenters) {
        const d = Math.hypot(candidate.x - other.x, candidate.y - other.y)
        if (d < minDist) minDist = d
        if (minDist < 90) break
      }
      const score = Math.min(minDist, MIN_GAP + 30) - radius * 0.08
      if (score > bestScore) {
        bestScore = score
        best = candidate
      }
    }
  }
  return best
}

/** Clean radial ego layout for a double-clicked entity: no overlaps, focus centered. */
export function layoutFocus(focusId: string, neighborIds: string[]): Map<string, LayoutPoint> {
  const result = new Map<string, LayoutPoint>()
  result.set(focusId, { x: -NODE_W / 2, y: -NODE_H / 2 })
  const neighbors = [...new Set(neighborIds)].filter((id) => id !== focusId).sort()
  const count = neighbors.length
  if (count === 0) return result
  const minRadius = 350
  const spacing = 290
  const radius = Math.max(
    minRadius,
    count === 1 ? minRadius : spacing / (2 * Math.sin(Math.PI / count)),
  )
  // Offset by half a step so a card never sits directly under the top-center HUD pill.
  const start = -Math.PI / 2 + Math.PI / count
  neighbors.forEach((id, index) => {
    const angle = start + (index / count) * Math.PI * 2
    result.set(id, {
      x: Math.cos(angle) * radius - NODE_W / 2,
      y: Math.sin(angle) * radius - NODE_H / 2,
    })
  })
  return result
}

/** Place newly discovered nodes around already placed neighbors without moving existing ones. */
export function placeNewNodes(
  existing: Map<string, LayoutPoint>,
  allIds: string[],
  edges: LayoutEdge[],
  newIds: string[],
): Map<string, LayoutPoint> {
  const uniqueNew = [...new Set(newIds)].filter((id) => !existing.has(id))
  if (uniqueNew.length === 0) return new Map()
  const { adj } = buildAdjacency(allIds, edges)
  const placedCenters = new Map<string, Center>()
  for (const [id, point] of existing) placedCenters.set(id, toCenter(point))
  const result = new Map<string, LayoutPoint>()
  const remaining = new Set(uniqueNew)
  const newSet = new Set(uniqueNew)

  const centerAll = (): Center => {
    if (placedCenters.size === 0) return { x: 0, y: 0 }
    let x = 0
    let y = 0
    for (const c of placedCenters.values()) {
      x += c.x
      y += c.y
    }
    return { x: x / placedCenters.size, y: y / placedCenters.size }
  }

  const parentOf = new Map<string, string | null>()

  while (remaining.size > 0) {
    let pick: string | null = null
    let parent: string | null = null
    for (const id of remaining) {
      const found = (adj.get(id) ?? []).find((n) => placedCenters.has(n))
      if (found) {
        pick = id
        parent = found
        break
      }
    }
    if (!pick) {
      pick = [...remaining][0]
      parent = null
    }
    remaining.delete(pick)
    parentOf.set(pick, parent)
    const origin = parent ? placedCenters.get(parent)! : centerAll()
    let preferredAngle: number | null = null
    if (parent) {
      const parentCenter = placedCenters.get(parent)!
      const existingNeighbors = (adj.get(parent) ?? [])
        .map((n) => placedCenters.get(n))
        .filter((c): c is Center => Boolean(c))
      if (existingNeighbors.length > 0) {
        let sumAngle = 0
        for (const n of existingNeighbors) {
          const a = Math.atan2(n.y - parentCenter.y, n.x - parentCenter.x)
          sumAngle += a
        }
        preferredAngle = Math.atan2(-Math.sin(sumAngle), -Math.cos(sumAngle))
      }
    }
    const center = findSpot(origin, [...placedCenters.values()], pick, preferredAngle)
    placedCenters.set(pick, center)
    const point = toTopLeft(center)
    result.set(pick, point)
  }

  // Local relaxation for the new nodes only: keep existing positions stable.
  const velocity = new Map<string, Center>()
  for (const id of uniqueNew) velocity.set(id, { x: 0, y: 0 })
  const existingCenters = [...existing.keys()].map((id) => placedCenters.get(id)!).filter(Boolean)
  for (let iter = 0; iter < 36; iter++) {
    for (const id of uniqueNew) {
      const v = velocity.get(id)!
      v.x *= 0.72
      v.y *= 0.72
      const c = placedCenters.get(id)!
      for (const other of [...existingCenters, ...[...placedCenters.entries()].filter(([oid]) => newSet.has(oid) && oid !== id).map(([, oc]) => oc)]) {
        let dx = c.x - other.x
        let dy = c.y - other.y
        let dist = Math.hypot(dx, dy)
        if (dist < 0.01) {
          dx = 1
          dy = 0
          dist = 1
        }
        if (dist < MIN_GAP) {
          const push = ((MIN_GAP - dist) / dist) * 0.14
          v.x += dx * push
          v.y += dy * push
        }
      }
      const parent = parentOf.get(id)
      if (parent) {
        const pc = placedCenters.get(parent)!
        const dx = pc.x - c.x
        const dy = pc.y - c.y
        const dist = Math.hypot(dx, dy) || 1
        const pull = ((dist - IDEAL_EDGE) / dist) * 0.02
        v.x += dx * pull
        v.y += dy * pull
      }
    }
    for (const id of uniqueNew) {
      const v = velocity.get(id)!
      const c = placedCenters.get(id)!
      c.x += Math.max(-36, Math.min(36, v.x))
      c.y += Math.max(-36, Math.min(36, v.y))
    }
  }

  resolveNodeOverlaps([...placedCenters.keys()], placedCenters, newSet)

  for (const id of uniqueNew) {
    result.set(id, toTopLeft(placedCenters.get(id)!))
  }
  return result
}

// ---------------- relation routing & label placement ----------------

function hashRelationId(value: string): number {
  let sum = 0
  for (let i = 0; i < value.length; i++) sum = (sum + value.charCodeAt(i) * (i + 1)) % 997
  return sum
}

function controlPoint(source: Center, target: Center, bend: number): Center {
  const dx = target.x - source.x
  const dy = target.y - source.y
  const length = Math.hypot(dx, dy) || 1
  return {
    x: (source.x + target.x) / 2 - (dy / length) * bend,
    y: (source.y + target.y) / 2 + (dx / length) * bend,
  }
}

function quadPoint(source: Center, control: Center, target: Center, t: number): Center {
  const inv = 1 - t
  return {
    x: inv * inv * source.x + 2 * inv * t * control.x + t * t * target.x,
    y: inv * inv * source.y + 2 * inv * t * control.y + t * t * target.y,
  }
}

function pointInsideCard(point: Center, card: Center, pad: number): boolean {
  return (
    Math.abs(point.x - card.x) <= NODE_W / 2 + pad &&
    Math.abs(point.y - card.y) <= NODE_H / 2 + pad
  )
}

/** Trim the center-to-center curve so its ends sit at the node card edges. */
function visibleCurvePath(source: Center, control: Center, target: Center): string {
  const steps = 64
  const pad = 2
  let tStart = 0
  for (let i = 1; i <= steps; i++) {
    const point = quadPoint(source, control, target, i / steps)
    if (pointInsideCard(point, source, pad)) continue
    let lo = (i - 1) / steps
    let hi = i / steps
    for (let k = 0; k < 12; k++) {
      const mid = (lo + hi) / 2
      if (pointInsideCard(quadPoint(source, control, target, mid), source, pad)) lo = mid
      else hi = mid
    }
    tStart = hi
    break
  }
  let tEnd = 1
  for (let i = steps - 1; i >= 0; i--) {
    const point = quadPoint(source, control, target, i / steps)
    if (pointInsideCard(point, target, pad)) continue
    let lo = i / steps
    let hi = (i + 1) / steps
    for (let k = 0; k < 12; k++) {
      const mid = (lo + hi) / 2
      if (pointInsideCard(quadPoint(source, control, target, mid), target, pad)) hi = mid
      else lo = mid
    }
    tEnd = lo
    break
  }
  if (tEnd <= tStart) {
    return `M ${source.x},${source.y} Q ${control.x},${control.y} ${target.x},${target.y}`
  }
  const start = quadPoint(source, control, target, tStart)
  const end = quadPoint(source, control, target, tEnd)
  const invStart = 1 - tStart
  const invEnd = 1 - tEnd
  const subControl = {
    x:
      invStart * invEnd * source.x +
      (invStart * tEnd + tStart * invEnd) * control.x +
      tStart * tEnd * target.x,
    y:
      invStart * invEnd * source.y +
      (invStart * tEnd + tStart * invEnd) * control.y +
      tStart * tEnd * target.y,
  }
  return `M ${start.x},${start.y} Q ${subControl.x},${subControl.y} ${end.x},${end.y}`
}

function labelSize(labels: string[], kind: RelationGeometryKind): { w: number; h: number } {
  if (labels.length <= 1) {
    const length = Math.max(1, (labels[0] ?? '').length)
    if (kind === 'selected') return { w: length * 9 + 32, h: 28 }
    if (kind === 'related') return { w: length * 8.4 + 28, h: 24 }
    return { w: length * 7.8 + 22, h: 20 }
  }
  // Grouped predicates render as wrapped chips inside one compact card.
  const padX = 6
  const padY = 5
  const gap = 3
  const chipHeight = 15
  const maxInner = 194
  const chipWidths = labels.map((label) => Math.max(1, label.length) * 6 + 12)
  const totalWidth = chipWidths.reduce((sum, width) => sum + width, 0) + gap * (labels.length - 1)
  let rows = 1
  let rowWidth = 0
  for (const chipWidth of chipWidths) {
    if (rowWidth > 0 && rowWidth + gap + chipWidth > maxInner) {
      rows += 1
      rowWidth = chipWidth
    } else {
      rowWidth += (rowWidth > 0 ? gap : 0) + chipWidth
    }
  }
  return {
    w: Math.min(totalWidth, maxInner) + padX * 2,
    h: rows * chipHeight + (rows - 1) * gap + padY * 2,
  }
}

function addBoxToGrid(grid: Map<string, Box[]>, box: Box, cell: number): void {
  const minX = Math.floor((box.x - box.w / 2) / cell)
  const maxX = Math.floor((box.x + box.w / 2) / cell)
  const minY = Math.floor((box.y - box.h / 2) / cell)
  const maxY = Math.floor((box.y + box.h / 2) / cell)
  for (let cy = minY; cy <= maxY; cy++) {
    for (let cx = minX; cx <= maxX; cx++) {
      const key = `${cx}:${cy}`
      let list = grid.get(key)
      if (!list) {
        list = []
        grid.set(key, list)
      }
      list.push(box)
    }
  }
}

function queryGrid(
  grid: Map<string, Box[]>,
  box: Box,
  cell: number,
  gap: number,
): Box[] {
  const minX = Math.floor((box.x - box.w / 2 - gap) / cell)
  const maxX = Math.floor((box.x + box.w / 2 + gap) / cell)
  const minY = Math.floor((box.y - box.h / 2 - gap) / cell)
  const maxY = Math.floor((box.y + box.h / 2 + gap) / cell)
  const out: Box[] = []
  const seen = new Set<Box>()
  for (let cy = minY; cy <= maxY; cy++) {
    for (let cx = minX; cx <= maxX; cx++) {
      const list = grid.get(`${cx}:${cy}`)
      if (!list) continue
      for (const item of list) {
        if (seen.has(item)) continue
        seen.add(item)
        out.push(item)
      }
    }
  }
  return out
}

function boxesOverlap(a: Box, b: Box, gap: number): boolean {
  return (
    Math.abs(a.x - b.x) * 2 < a.w + b.w + gap * 2 &&
    Math.abs(a.y - b.y) * 2 < a.h + b.h + gap * 2
  )
}

function segmentHitsBox(a: Center, b: Center, box: Box, pad: number): boolean {
  const minX = box.x - box.w / 2 - pad
  const maxX = box.x + box.w / 2 + pad
  const minY = box.y - box.h / 2 - pad
  const maxY = box.y + box.h / 2 + pad
  let t0 = 0
  let t1 = 1
  const dx = b.x - a.x
  const dy = b.y - a.y
  const clip = (p: number, q: number): boolean => {
    if (p === 0) return q >= 0
    const r = q / p
    if (p < 0) {
      if (r > t1) return false
      if (r > t0) t0 = r
    } else {
      if (r < t0) return false
      if (r < t1) t1 = r
    }
    return true
  }
  return (
    clip(-dx, a.x - minX) &&
    clip(dx, maxX - a.x) &&
    clip(-dy, a.y - minY) &&
    clip(dy, maxY - a.y)
  )
}

const KIND_PRIORITY: Record<RelationGeometryKind, number> = {
  normal: 1,
  related: 2,
  selected: 3,
}

/**
 * Route every relation around node cards and place its label where it does not
 * touch a card or another label. Unplaced labels stay hidden instead of overlapping.
 */
export function layoutRelationGeometry(
  inputs: RelationGeometryInput[],
  positions: Map<string, LayoutPoint>,
): Map<string, RelationGeometry> {
  const result = new Map<string, RelationGeometry>()
  const NODE_CELL = 220
  const LABEL_CELL = 200
  const nodeBoxes: Box[] = [...positions.entries()].map(([id, point]) => ({
    id,
    x: point.x + NODE_W / 2,
    y: point.y + NODE_H / 2,
    w: NODE_W,
    h: NODE_H,
  }))
  const nodeGrid = new Map<string, Box[]>()
  for (const box of nodeBoxes) addBoxToGrid(nodeGrid, box, NODE_CELL)

  type Route = { source: Center; control: Center; target: Center; path: string }
  const routes = new Map<string, Route>()

  const curveHitsNode = (route: Route, relation: RelationGeometryInput): number => {
    const steps = 32
    let hits = 0
    let previous = route.source
    for (let step = 1; step <= steps; step++) {
      const current = quadPoint(route.source, route.control, route.target, step / steps)
      const segmentBox: Box = {
        x: (previous.x + current.x) / 2,
        y: (previous.y + current.y) / 2,
        w: Math.abs(current.x - previous.x),
        h: Math.abs(current.y - previous.y),
      }
      let collides = false
      for (const box of queryGrid(nodeGrid, segmentBox, NODE_CELL, EDGE_NODE_PAD)) {
        if (box.id === relation.source || box.id === relation.target) continue
        if (segmentHitsBox(previous, current, box, EDGE_NODE_PAD)) {
          collides = true
          break
        }
      }
      if (collides) hits++
      previous = current
    }
    return hits
  }

  for (const relation of inputs) {
    const sourcePos = positions.get(relation.source)
    const targetPos = positions.get(relation.target)
    if (!sourcePos || !targetPos || relation.source === relation.target) continue
    const source = toCenter(sourcePos)
    const target = toCenter(targetPos)
    const dx = target.x - source.x
    const dy = target.y - source.y
    const length = Math.hypot(dx, dy) || 1
    const sign = hashRelationId(`rel:${relation.id}`) % 2 === 0 ? 1 : -1
    const natural = Math.min(78, length * 0.12) * sign
    const bends: number[] = []
    const addBend = (value: number) => {
      if (!bends.some((existing) => Math.abs(existing - value) < 0.01)) bends.push(value)
    }
    addBend(natural)
    addBend(-natural)
    addBend(0)
    for (const magnitude of [40, 80, 130, 190, 260]) {
      addBend(sign * magnitude)
      addBend(-sign * magnitude)
    }
    const makeRoute = (bend: number): Route => {
      const control = controlPoint(source, target, bend)
      return {
        source,
        control,
        target,
        path: visibleCurvePath(source, control, target),
      }
    }
    const naturalRoute = makeRoute(natural)
    let chosen: Route | null = null
    for (const bend of bends) {
      const route = makeRoute(bend)
      if (curveHitsNode(route, relation) === 0) {
        chosen = route
        break
      }
    }
    routes.set(relation.id, chosen ?? naturalRoute)
  }

  const labelGrid = new Map<string, Box[]>()
  const ordered = inputs
    .filter((relation) => routes.has(relation.id))
    .sort((a, b) => {
      const priority = KIND_PRIORITY[b.kind] - KIND_PRIORITY[a.kind]
      if (priority !== 0) return priority
      return a.id < b.id ? -1 : a.id > b.id ? 1 : 0
    })

  const tOffsets = [0.5, 0.42, 0.58, 0.34, 0.66, 0.26, 0.74, 0.18, 0.82]
  const offsets = [0, 22, -22, 44, -44, 72, -72, 104, -104, 142, -142, 188, -188]

  for (const relation of ordered) {
    const route = routes.get(relation.id)
    if (!route) continue
    const size = labelSize(relation.labels, relation.kind)
    const edgeLength =
      Math.hypot(route.target.x - route.source.x, route.target.y - route.source.y) || 1
    const candidates: Array<{ x: number; y: number; score: number }> = []
    const c1x = route.control.x - route.source.x
    const c1y = route.control.y - route.source.y
    const c2x = route.target.x - route.control.x
    const c2y = route.target.y - route.control.y
    for (const t of tOffsets) {
      const point = quadPoint(route.source, route.control, route.target, t)
      const tx = 2 * (1 - t) * c1x + 2 * t * c2x
      const ty = 2 * (1 - t) * c1y + 2 * t * c2y
      const tlen = Math.hypot(tx, ty) || 1
      const nx = -ty / tlen
      const ny = tx / tlen
      for (const offset of offsets) {
        candidates.push({
          x: point.x + nx * offset,
          y: point.y + ny * offset,
          score: Math.abs(t - 0.5) * edgeLength * 1.8 + Math.abs(offset),
        })
      }
    }
    candidates.sort((a, b) => a.score - b.score)

    let placed: { x: number; y: number } | null = null
    for (const candidate of candidates) {
      const box: Box = { x: candidate.x, y: candidate.y, w: size.w, h: size.h }
      let blocked = false
      for (const nodeBox of queryGrid(nodeGrid, box, NODE_CELL, LABEL_GAP)) {
        if (boxesOverlap(box, nodeBox, LABEL_GAP)) {
          blocked = true
          break
        }
      }
      if (blocked) continue
      for (const other of queryGrid(labelGrid, box, LABEL_CELL, LABEL_GAP)) {
        if (boxesOverlap(box, other, LABEL_GAP)) {
          blocked = true
          break
        }
      }
      if (blocked) continue
      placed = candidate
      addBoxToGrid(labelGrid, box, LABEL_CELL)
      break
    }
    result.set(relation.id, {
      path: route.path,
      labelX: placed?.x ?? 0,
      labelY: placed?.y ?? 0,
      labelVisible: placed !== null,
    })
  }
  return result
}
