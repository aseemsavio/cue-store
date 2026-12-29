// Deterministic layout helpers for the knowledge graph canvas.
// Positions are top-left coordinates in React Flow space.

export const NODE_W = 208
export const NODE_H = 56

const IDEAL_EDGE = 310
const MIN_GAP = 252
const RING_STEP = 300

export type LayoutPoint = { x: number; y: number }
export type LayoutEdge = { source: string; target: string }

type Center = { x: number; y: number }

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

  for (const id of uniqueNew) {
    result.set(id, toTopLeft(placedCenters.get(id)!))
  }
  return result
}
