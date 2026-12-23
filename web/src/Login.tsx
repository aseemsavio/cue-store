import { Database } from 'lucide-react'

export function Login({ authError }: { authError?: string }) {
  const here = window.location.pathname + window.location.search
  const queryError = new URLSearchParams(window.location.search).get('auth_error') || ''
  const error = authError || queryError
  const cleanHere = here.startsWith('/?auth_error') ? '/' : here
  if (cleanHere !== here) window.history.replaceState({}, '', cleanHere)
  const returnTo = cleanHere.startsWith('/') ? cleanHere : '/'
  const loginHref = `/auth/login?return_to=${encodeURIComponent(returnTo)}`

  return (
    <main className="signin">
      <div className="signin-inner">
        <span className="signin-mark" aria-hidden="true">
          <Database size={24} strokeWidth={1.9} />
        </span>
        <h1 className="signin-title">Cue Store</h1>
        <p className="signin-copy">Temporal memory</p>
        <a className="btn primary" href={loginHref}>
          Sign in with SSO
        </a>
        {error && (
          <div className="signin-error" role="alert">
            {error}
          </div>
        )}
      </div>
    </main>
  )
}
