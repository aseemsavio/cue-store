import { useEffect, useState } from 'react'
import { Eye, Search } from 'lucide-react'
import { ApiError, IMPERSONATE_KEY, api, initials, type AdminUser, type Whoami } from './api'

export function Admin({ user }: { user: Whoami }) {
  const [q, setQ] = useState('')
  const [users, setUsers] = useState<AdminUser[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState('')

  useEffect(() => {
    if (!user.is_admin) return
    let live = true
    const handle = window.setTimeout(() => {
      setLoading(true)
      api
        .adminUsers(q.trim())
        .then((r) => {
          if (!live) return
          setUsers(r.users)
          setError('')
        })
        .catch((e) => {
          if (!live) return
          setError(e instanceof ApiError ? e.message : 'Could not load users')
        })
        .finally(() => {
          if (live) setLoading(false)
        })
    }, 160)
    return () => {
      live = false
      window.clearTimeout(handle)
    }
  }, [q, user.is_admin])

  const impersonate = (u: AdminUser) => {
    if (u.id === user.user_id) return
    sessionStorage.setItem(IMPERSONATE_KEY, u.id)
    window.location.href = '/'
  }

  return (
    <div className="page">
      <div className="page-head">
        <h1 className="page-title">Users</h1>
        <label className="filter">
          <Search size={14} />
          <input
            value={q}
            onChange={(e) => setQ(e.target.value)}
            placeholder="Filter"
            aria-label="Filter users"
          />
        </label>
      </div>

      {error && (
        <div className="page-error" role="alert">
          {error}
        </div>
      )}
      {loading && users.length === 0 && <div className="page-empty">Loading</div>}

      {!loading && !error && users.length === 0 && <div className="page-empty">No users</div>}

      <div className="user-list">
        {users.map((u) => {
          const self = u.id === user.user_id
          return (
            <div key={u.id} className={`user-row ${self ? 'self' : ''}`}>
              <div className="user-row-main">
                <span className="user-avatar">{initials(u.email, u.display_name)}</span>
                <span className="user-info">
                  <span className="user-name">
                    {u.display_name || u.email}
                    {u.is_admin && <span className="badge-admin">admin</span>}
                    {self && <span className="badge-active">you</span>}
                  </span>
                  <span className="user-email">{u.email}</span>
                </span>
              </div>
              {!self && user.can_impersonate && (
                <button className="impersonate-btn" type="button" onClick={() => impersonate(u)}>
                  <Eye size={13} /> Impersonate
                </button>
              )}
            </div>
          )
        })}
      </div>
    </div>
  )
}
