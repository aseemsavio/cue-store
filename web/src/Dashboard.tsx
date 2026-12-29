import { useCallback, useEffect, useState } from 'react'
import { Link } from 'react-router-dom'
import { Boxes, Database, FileText, GitBranch, Layers, Search, Waypoints } from 'lucide-react'
import { ApiError, api, type StorageStats } from './api'

const KINDS: Array<{ key: keyof StorageStats['kinds']; label: string }> = [
  { key: 'fact', label: 'Facts' },
  { key: 'preference', label: 'Preferences' },
  { key: 'event', label: 'Events' },
  { key: 'skill', label: 'Skills' },
  { key: 'note', label: 'Notes' },
]

const fmt = new Intl.NumberFormat()

function value(n: number | undefined, loading: boolean): string {
  if (loading && n === undefined) return ''
  return n === undefined ? '-' : fmt.format(n)
}

export function Dashboard() {
  const [stats, setStats] = useState<StorageStats | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')

  const load = useCallback(async () => {
    setLoading(true)
    setError('')
    try {
      setStats(await api.stats())
    } catch (e) {
      setError(e instanceof ApiError ? e.message : 'Could not load stats')
    } finally {
      setLoading(false)
    }
  }, [])

  useEffect(() => {
    load()
  }, [load])

  useEffect(() => {
    const onVisible = () => {
      if (document.visibilityState === 'visible') load()
    }
    document.addEventListener('visibilitychange', onVisible)
    return () => document.removeEventListener('visibilitychange', onVisible)
  }, [load])

  const cards = [
    { key: 'relations', label: 'Graph relations', icon: GitBranch, value: stats?.relations },
    { key: 'entities', label: 'Entities', icon: Boxes, value: stats?.entities },
    { key: 'vectors', label: 'Vectors', icon: Waypoints, value: stats?.vectors },
    { key: 'documents', label: 'Documents', icon: FileText, value: stats?.documents },
    { key: 'chunks', label: 'Chunks', icon: Layers, value: stats?.chunks },
  ]

  return (
    <div className="dash">
      <header className="dash-head">
        <div className="dash-heading">
          <h1>Overview</h1>
          <p>Stored memories, graph connections, and document chunks.</p>
        </div>
        <Link to="/search" state={{ focusSearch: true }} className="dash-search">
          <Search size={15} aria-hidden="true" />
          <span>Search your memory</span>
          <kbd>/</kbd>
        </Link>
      </header>

      {error && (
        <div className="dash-error" role="alert">
          {error}
        </div>
      )}

      <section className={`metric-grid ${loading && stats ? 'refreshing' : ''}`} aria-label="Storage metrics">
        <article className="metric-card metric-memories" data-metric="memories">
          <div className="metric-main">
            <span className="metric-label">
              <Database size={15} strokeWidth={1.9} />
              Memories
            </span>
            <div className={`metric-value ${loading && !stats ? 'skeleton' : ''}`}>
              {loading && !stats ? '000' : value(stats?.memories, loading)}
            </div>
          </div>
          <div className="kind-grid">
            {KINDS.map((k) => (
              <div className={`kind-stat kind-${k.key}`} key={k.key}>
                <span className="kind-name">{k.label}</span>
                <b>{loading && !stats ? '-' : fmt.format(stats?.kinds[k.key] ?? 0)}</b>
              </div>
            ))}
          </div>
        </article>

        {cards.map((c) => {
          const Icon = c.icon
          return (
            <article className="metric-card" data-metric={c.key} key={c.key}>
              <div className="metric-top">
                <span className="metric-label">{c.label}</span>
                <Icon size={16} strokeWidth={1.9} className="metric-icon" />
              </div>
              <div className={`metric-value ${loading && !stats ? 'skeleton' : ''}`}>
                {loading && !stats ? '000' : value(c.value, loading)}
              </div>
              {c.key === 'documents' && stats && stats.versions > 0 && (
                <div className="metric-note">{fmt.format(stats.versions)} versions</div>
              )}
            </article>
          )
        })}
      </section>
    </div>
  )
}
