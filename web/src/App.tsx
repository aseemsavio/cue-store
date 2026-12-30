import { useEffect, useState } from 'react'
import { Navigate, Route, Routes, useLocation, useNavigate } from 'react-router-dom'
import {
  Database,
  ExternalLink,
  Eye,
  Github,
  LogOut,
  Moon,
  Network,
  Sun,
  User as UserIcon,
  Users,
} from 'lucide-react'
import { ApiError, IMPERSONATE_KEY, api, type Whoami } from './api'
import { Login } from './Login'
import { Dashboard } from './Dashboard'
import { Admin } from './Admin'
import { Search as SearchPage } from './Search'
import { Graph as GraphPage } from './Graph'
import { Logo } from './Logo'
import { SpaceProvider } from './space'
import { SpaceSwitcher } from './SpaceSwitcher'

type Page = 'storage' | 'search' | 'admin' | 'graph'
type Theme = 'dark' | 'light'

function pageFromPath(path: string): Page {
  if (path.startsWith('/admin')) return 'admin'
  if (path.startsWith('/storage')) return 'storage'
  if (path.startsWith('/graph')) return 'graph'
  return 'search'
}

function currentTheme(): Theme {
  return document.documentElement.dataset.theme === 'light' ? 'light' : 'dark'
}

export default function App() {
  const [user, setUser] = useState<Whoami | null>(null)
  const [loading, setLoading] = useState(true)
  const [authError, setAuthError] = useState('')
  const [menuOpen, setMenuOpen] = useState(false)
  const [theme, setTheme] = useState<Theme>(currentTheme)
  const [version, setVersion] = useState('')
  const [repo, setRepo] = useState('https://github.com/aseemsavio/cue-store')
  const location = useLocation()
  const navigate = useNavigate()
  const page = pageFromPath(location.pathname)

  const go = (to: string) => {
    navigate(to)
    setMenuOpen(false)
  }

  useEffect(() => {
    document.documentElement.dataset.theme = theme
    const meta = document.querySelector('meta[name="color-scheme"]')
    if (meta) meta.setAttribute('content', theme)
    try {
      localStorage.setItem('cue_store_theme', theme)
    } catch {
      // The theme still applies for this page view if storage is unavailable.
    }
  }, [theme])

  useEffect(() => {
    let live = true
    api
      .whoami()
      .then((u) => {
        if (live) {
          setUser(u)
          setAuthError('')
        }
      })
      .catch((e) => {
        if (!live) return
        if (!(e instanceof ApiError && e.status === 401)) {
          setAuthError(e instanceof Error ? e.message : 'Could not reach Cue Store')
        }
      })
      .finally(() => {
        if (live) setLoading(false)
      })
    const onUnauthorized = () => setUser(null)
    window.addEventListener('cue-store:unauthorized', onUnauthorized)
    return () => {
      live = false
      window.removeEventListener('cue-store:unauthorized', onUnauthorized)
    }
  }, [])

  useEffect(() => {
    document.title =
      page === 'admin'
        ? 'Users · Cue Store'
        : page === 'storage'
          ? 'Storage · Cue Store'
          : page === 'graph'
            ? 'Graph · Cue Store'
            : 'Search · Cue Store'
  }, [page])

  useEffect(() => {
    if (!user) return
    let live = true
    api
      .version()
      .then((r) => {
        if (!live) return
        setVersion(r.version)
        if (r.repo) setRepo(r.repo)
      })
      .catch(() => {})
    return () => {
      live = false
    }
  }, [user])

  useEffect(() => {
    if (user && page === 'admin' && !user.is_admin) {
      navigate('/', { replace: true })
    }
  }, [user, page, navigate])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMenuOpen(false)
      if (page === 'search' || page === 'graph') return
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
        setMenuOpen(false)
        navigate('/', { state: { focusSearch: true } })
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [page, navigate])

  const logout = async () => {
    setMenuOpen(false)
    try {
      await api.logout()
    } catch {
      // Clear local state even if the session was already gone.
    }
    sessionStorage.removeItem(IMPERSONATE_KEY)
    setUser(null)
    go('/')
  }

  const exitImpersonation = () => {
    sessionStorage.removeItem(IMPERSONATE_KEY)
    window.location.reload()
  }

  if (loading) return <div className="loading">Loading</div>
  if (!user) return <Login authError={authError} />

  const impersonating = user.impersonating

  return (
    <SpaceProvider>
      <div className="app-shell">
      <header className="topbar">
        <a
          className="brand"
          href="/"
          onClick={(e) => {
            e.preventDefault()
            go('/')
          }}
          aria-label="Cue Store"
        >
          <span className="brand-mark">
            <Logo size={28} />
          </span>
          <span className="lbl">Cue Store</span>
        </a>
        <SpaceSwitcher />
        <div className="spacer" />
        <button
          className={`iconbtn ${page === 'graph' ? 'on' : ''}`}
          type="button"
          aria-label="Knowledge graph"
          aria-current={page === 'graph' ? 'page' : undefined}
          title="Knowledge graph"
          onClick={() => go('/graph')}
        >
          <Network size={18} />
        </button>
        <button
          className="theme-toggle"
          type="button"
          role="switch"
          aria-checked={theme === 'light'}
          aria-label="Toggle light mode"
          title={theme === 'light' ? 'Switch to dark mode' : 'Switch to light mode'}
          onClick={() => setTheme((t) => (t === 'light' ? 'dark' : 'light'))}
        >
          <span className="theme-track" aria-hidden="true">
            <Sun size={12} strokeWidth={2.2} className="theme-sun" />
            <Moon size={12} strokeWidth={2.2} className="theme-moon" />
            <span className="theme-thumb" />
          </span>
        </button>
        <div className="account-wrap">
          <button
            className="iconbtn"
            type="button"
            onClick={() => setMenuOpen((m) => !m)}
            aria-label="Account menu"
            aria-expanded={menuOpen}
          >
            <UserIcon size={18} />
          </button>
          {menuOpen && (
            <>
              <div className="menu-backdrop" onClick={() => setMenuOpen(false)} />
              <div className="menu" role="menu">
                <div className="mhead">
                  <b>{impersonating ? impersonating.target_email : user.display_name || user.email}</b>
                  <span>{impersonating ? `via ${impersonating.actor_email}` : user.email}</span>
                </div>
                <button type="button" onClick={() => go('/storage')}>
                  <Database size={15} /> Storage
                </button>
                {user.is_admin && (
                  <button type="button" onClick={() => go('/admin')}>
                    <Users size={15} /> Users
                  </button>
                )}
                <div className="menu-sep" />
                <button type="button" onClick={logout}>
                  <LogOut size={15} /> Sign out
                </button>
                <a
                  className="menu-foot"
                  href={repo}
                  target="_blank"
                  rel="noreferrer"
                  onClick={() => setMenuOpen(false)}
                >
                  <Github size={14} />
                  <span>{version ? `cue-store v${version}` : 'cue-store'}</span>
                  <ExternalLink size={11} />
                </a>
              </div>
            </>
          )}
        </div>
      </header>

      {impersonating && (
        <div className="imp-sticky">
          <div className="impbanner" role="status">
            <Eye size={15} />
            <span>
              Impersonating <b>{impersonating.target_email}</b>
            </span>
            <button className="btn ghost" type="button" onClick={exitImpersonation}>
              Exit
            </button>
          </div>
        </div>
      )}

      <main>
        <Routes>
          <Route path="/" element={<SearchPage user={user} />} />
          <Route path="/graph" element={<GraphPage user={user} />} />
          <Route path="/storage" element={<Dashboard />} />
          <Route
            path="/admin/*"
            element={user.is_admin ? <Admin user={user} /> : <Navigate to="/" replace />}
          />
          <Route path="*" element={<Navigate to="/" replace />} />
        </Routes>
      </main>
      </div>
    </SpaceProvider>
  )
}
