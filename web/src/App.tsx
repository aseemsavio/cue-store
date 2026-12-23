import { useCallback, useEffect, useState } from 'react'
import { ExternalLink, Eye, Github, LogOut, Moon, Sun, User as UserIcon, Users } from 'lucide-react'
import { ApiError, IMPERSONATE_KEY, api, type Whoami } from './api'
import { Login } from './Login'
import { Dashboard } from './Dashboard'
import { Admin } from './Admin'
import { Logo } from './Logo'

type Page = 'dashboard' | 'admin'
type Theme = 'dark' | 'light'

function pageFromPath(path: string): Page {
  return path.startsWith('/admin') ? 'admin' : 'dashboard'
}

function currentTheme(): Theme {
  return document.documentElement.dataset.theme === 'light' ? 'light' : 'dark'
}

export default function App() {
  const [user, setUser] = useState<Whoami | null>(null)
  const [loading, setLoading] = useState(true)
  const [authError, setAuthError] = useState('')
  const [path, setPath] = useState(() => window.location.pathname)
  const [menuOpen, setMenuOpen] = useState(false)
  const [theme, setTheme] = useState<Theme>(currentTheme)
  const [version, setVersion] = useState('')
  const [repo, setRepo] = useState('https://github.com/aseemsavio/cue-store')

  const go = useCallback((to: string) => {
    if (to !== window.location.pathname + window.location.search) {
      window.history.pushState({}, '', to)
    }
    setPath(window.location.pathname)
    setMenuOpen(false)
  }, [])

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
    const onPop = () => {
      setPath(window.location.pathname)
      setMenuOpen(false)
    }
    window.addEventListener('popstate', onPop)
    return () => window.removeEventListener('popstate', onPop)
  }, [])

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
    document.title = pageFromPath(path) === 'admin' ? 'Users · Cue Store' : 'Cue Store'
  }, [path])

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
    if (user && pageFromPath(path) === 'admin' && !user.is_admin) {
      window.history.replaceState({}, '', '/')
      setPath('/')
    }
  }, [user, path])

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setMenuOpen(false)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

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

  const page = pageFromPath(path)
  const impersonating = user.impersonating

  return (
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
        <div className="spacer" />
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
                {user.is_admin && (
                  <>
                    <button type="button" onClick={() => go('/admin')}>
                      <Users size={15} /> Users
                    </button>
                    <div className="menu-sep" />
                  </>
                )}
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

      <main>{page === 'admin' && user.is_admin ? <Admin user={user} /> : <Dashboard />}</main>
    </div>
  )
}
