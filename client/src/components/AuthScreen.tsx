import { getDeviceToken, setDeviceToken } from '../deviceToken'
import React, { useEffect, useState } from 'react'
import { useGameStore } from '../store/gameStore'

type AuthMode = 'login' | 'register'

export function AuthScreen() {
  const [mode, setMode] = useState<AuthMode>('login')
  const [username, setUsername] = useState('')
  const [password, setPassword] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [loading, setLoading] = useState(false)

  // Until the server says otherwise; it has the last word either way
  const [canRegister, setCanRegister] = useState(true)

  const login = useGameStore((s) => s.login)
  const notice = useGameStore((s) => s.loginNotice)

  useEffect(() => {
    fetch('/auth/registration')
      .then((response) => response.json())
      .then(({ registration }) => {
        if (registration !== 'closed') return
        setCanRegister(false)
        setMode('login')
      })
      .catch(() => {
        // Registering then answers for itself
      })
  }, [])

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault()
    setError(null)
    setLoading(true)

    try {
      const endpoint = mode === 'login' ? '/auth/login' : '/auth/register'
      const response = await fetch(endpoint, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(
          mode === 'login'
            ? { username, password, device_token: getDeviceToken(username) }
            : { username, password },
        ),
      })

      const data = await response.json()

      if (!response.ok) {
        throw new Error(data.error || 'Authentication failed')
      }

      setDeviceToken(username, data.device_token)
      login(data.token, username)
    } catch (err) {
      setError(err instanceof Error ? err.message : 'An error occurred')
    } finally {
      setLoading(false)
    }
  }

  return (
    <div className="auth-screen flex items-center justify-center h-full">
      <div className="auth-container panel p-4" style={{ width: '320px' }}>
        <h1 className="text-xl text-highlight" style={{ marginBottom: '1rem', textAlign: 'center' }}>
          Mudcroft
        </h1>

        {notice && (
          <div role="status" className="text-sm" style={{ marginBottom: '1rem', textAlign: 'center' }}>
            {notice}
          </div>
        )}

        {canRegister && <div className="auth-tabs flex gap-2" style={{ marginBottom: '1rem' }}>
          <button
            type="button"
            data-testid="auth-tab-login"
            aria-pressed={mode === 'login'}
            onClick={() => setMode('login')}
            style={{
              flex: 1,
              opacity: mode === 'login' ? 1 : 0.6,
            }}
          >
            Login
          </button>
          <button
            type="button"
            data-testid="auth-tab-register"
            aria-pressed={mode === 'register'}
            onClick={() => setMode('register')}
            style={{
              flex: 1,
              opacity: mode === 'register' ? 1 : 0.6,
            }}
          >
            Register
          </button>
        </div>}

        <form onSubmit={handleSubmit} className="flex flex-col gap-2">
          <input
            type="text"
            data-testid="auth-username"
            aria-label="Username"
            placeholder="Username"
            value={username}
            onChange={(e) => setUsername(e.target.value)}
            required
            minLength={3}
            autoComplete="username"
          />
          <input
            type="password"
            data-testid="auth-password"
            aria-label="Password"
            placeholder="Password"
            value={password}
            onChange={(e) => setPassword(e.target.value)}
            required
            minLength={6}
            autoComplete={mode === 'login' ? 'current-password' : 'new-password'}
          />

          {error && (
            <div className="text-error text-sm" role="alert" data-testid="auth-error" style={{ padding: '0.5rem' }}>
              {error}
            </div>
          )}

          <button type="submit" data-testid="auth-submit" disabled={loading} style={{ marginTop: '0.5rem' }}>
            {loading ? '...' : mode === 'login' ? 'Enter' : 'Create Account'}
          </button>
        </form>

        <div className="text-muted text-sm" style={{ marginTop: '1rem', textAlign: 'center' }}>
          {!canRegister
            ? 'New accounts are closed on this server'
            : mode === 'login'
              ? "Don't have an account? Click Register"
              : 'Already have an account? Click Login'}
        </div>
      </div>
    </div>
  )
}
