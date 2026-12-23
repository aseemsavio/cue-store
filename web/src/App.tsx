import { useCallback, useEffect, useState } from 'react'
import { Database, ExternalLink, Eye, Github, LogOut, User as UserIcon, Users } from 'lucide-react'
import { ApiError, IMPERSONATE_KEY, api, type Whoami } from './api'
import { Login } from './Login'
import { Dashboard } from './Dashboard'
import { Admin } from './Admin'

type Page = 'dashboard' | 'admin'

function pageFromPath(path: string): Page {
  return path.startsWith('/admin') ? 'admin' : 'dashboard'
}

export default function App() {
  const [user, setUser] = useState<Whoami | null>(null)
  const [loading, setLoading] = useState(true)
  const [authError, setAuthError] = useState('')
  const [path, setPath] = useState(() => window.location.pathname)
  const [menuOpen, setMenuOpen] = useState(false)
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
          <span className="brand-dot">
            <Database size={14} strokeWidth={2} />
          </span>
          <span className="lbl">Cue Store</span>
        </a>
        {user.is_admin && (
          <nav className="topnav" aria-label="Primary">
            <button
              type="button"
              className={`navlink ${page === 'admin' ? 'on' : ''}`}
              onClick={() => go('/admin')}
            >
              <Users size={15} /> Users
            </button>
          </nav>
        )}
        <div className="spacer" />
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
