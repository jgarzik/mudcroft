import { useState } from 'react'
import { canAdmin, type World } from '../api'
import { useLoaded } from '../hooks/useLoaded'
import { useGameStore } from '../store/gameStore'
import { CreateWorldDialog } from './CreateWorldDialog'
import { PasswordDialog } from './PasswordDialog'
import { ServerPanel } from './ServerPanel'
import { WorldPanel } from './WorldPanel'

/** The window open over the list */
type Open = { kind: 'create' | 'password' | 'server' } | { kind: 'world'; world: World }

export function UniverseSelect() {
  const [selectedId, setSelectedId] = useState<string | null>(null)
  const [entering, setEntering] = useState(false)
  const [open, setOpen] = useState<Open | null>(null)

  const setUniverse = useGameStore((s) => s.setUniverse)
  const logout = useGameStore((s) => s.logout)
  const username = useGameStore((s) => s.username)
  const token = useGameStore((s) => s.token)

  const { data: worlds, error, reload } = useLoaded<World[]>('/universe/list')
  const universes = worlds ?? []
  const loading = !worlds && !error
  // What this account may do is the server's to say, each time
  const account = useLoaded<{ access_level?: string }>(
    `/auth/validate?token=${encodeURIComponent(token ?? '')}`,
  )
  const serverAdmin = canAdmin(account.data?.access_level ?? 'player')
  const close = () => setOpen(null)

  const handleSelect = (id: string) => {
    setSelectedId(id)
  }

  // `id` lets a double-click enter before the selection state has updated
  const handleEnter = (id: string | null = selectedId) => {
    if (!id) return
    setSelectedId(id)
    setEntering(true)
    // Brief delay for visual feedback
    setTimeout(() => {
      setUniverse(id)
    }, 300)
  }

  return (
    <div className="universe-select flex items-center justify-center h-full">
      {open?.kind === 'create' && (
        <CreateWorldDialog
          onClose={close}
          onCreated={(id) => {
            close()
            reload()
            setSelectedId(id)
          }}
        />
      )}
      {open?.kind === 'password' && <PasswordDialog onClose={close} />}
      {open?.kind === 'server' && <ServerPanel onClose={close} />}
      {open?.kind === 'world' && (
        <WorldPanel
          world={open.world}
          canDelete={serverAdmin || open.world.access_level === 'owner'}
          onClose={close}
          onDeleted={() => {
            close()
            reload()
            setSelectedId(null)
          }}
        />
      )}
      <div
        className="panel p-4"
        style={{
          width: '420px',
          maxHeight: '80vh',
          display: 'flex',
          flexDirection: 'column',
        }}
      >
        {/* Header */}
        <div style={{ marginBottom: '1.5rem', textAlign: 'center' }}>
          <h1
            className="text-highlight"
            style={{
              fontSize: 'var(--font-size-xl)',
              marginBottom: '0.5rem',
              letterSpacing: '2px',
              textShadow: '2px 2px 0 #000055',
            }}
          >
            CHOOSE YOUR WORLD
          </h1>
          <div className="text-muted text-sm">
            Welcome, <span className="text-primary">{username}</span>
          </div>
        </div>

        {/* Universe List */}
        <div
          style={{
            flex: 1,
            overflow: 'auto',
            marginBottom: '1rem',
            border: 'var(--border-width) solid var(--color-border)',
            background: 'var(--color-background)',
            minHeight: '200px',
          }}
        >
          {loading && (
            <div
              className="flex items-center justify-center"
              style={{ padding: '2rem' }}
            >
              <span className="text-muted blink">Loading worlds...</span>
            </div>
          )}

          {error && (
            <div
              className="flex items-center justify-center"
              style={{ padding: '2rem' }}
            >
              <span className="text-error">{error}</span>
            </div>
          )}

          {!loading && !error && universes.length === 0 && (
            <div
              className="flex flex-col items-center justify-center"
              style={{ padding: '2rem', gap: '1rem' }}
            >
              <span className="text-muted" data-testid="no-universes">No worlds available</span>
              <span className="text-sm text-muted">
                {serverAdmin ? 'Create the first one below' : 'An admin of this server can create one'}
              </span>
            </div>
          )}

          {!loading && !error && universes.length > 0 && (
            <ul data-testid="universe-list" style={{ listStyle: 'none', padding: 0, margin: 0 }}>
              {universes.map((universe, index) => (
                <li
                  key={universe.id}
                  data-testid="universe-item"
                  data-universe-id={universe.id}
                  aria-selected={selectedId === universe.id}
                  onClick={() => handleSelect(universe.id)}
                  onDoubleClick={() => handleEnter(universe.id)}
                  className={`universe-item ${selectedId === universe.id ? 'selected' : ''}`}
                  style={{
                    padding: '0.75rem 1rem',
                    cursor: 'pointer',
                    borderBottom:
                      index < universes.length - 1
                        ? '1px solid var(--color-border)'
                        : 'none',
                    background:
                      selectedId === universe.id
                        ? 'var(--color-primary)'
                        : 'transparent',
                    color:
                      selectedId === universe.id
                        ? 'var(--color-background)'
                        : 'var(--color-text)',
                    transition: 'background 0.15s, color 0.15s',
                    display: 'flex',
                    alignItems: 'center',
                    gap: '0.75rem',
                  }}
                >
                  <span
                    style={{
                      color:
                        selectedId === universe.id
                          ? 'var(--color-background)'
                          : 'var(--color-highlight)',
                      fontFamily: 'var(--font-family-mono)',
                    }}
                  >
                    {selectedId === universe.id ? '>' : '\u00A0'}
                  </span>
                  <div style={{ flex: 1 }}>
                    <div style={{ fontWeight: 'bold' }}>{universe.name}</div>
                    <div
                      className="text-sm"
                      style={{
                        opacity: 0.7,
                        fontFamily: 'var(--font-family-mono)',
                      }}
                    >
                      {universe.id}
                    </div>
                  </div>
                  {canAdmin(universe.access_level) && (
                    <button
                      type="button"
                      className="small"
                      aria-label={`Manage ${universe.name}`}
                      onClick={(e) => {
                        e.stopPropagation()
                        setOpen({ kind: 'world', world: universe })
                      }}
                      onDoubleClick={(e) => e.stopPropagation()}
                    >
                      Manage
                    </button>
                  )}
                </li>
              ))}
            </ul>
          )}
        </div>

        {/* Actions */}
        <div className="flex gap-2">
          <button
            type="button"
            onClick={logout}
            style={{
              flex: 1,
              opacity: 0.8,
            }}
          >
            Logout
          </button>
          <button
            type="button"
            data-testid="enter-world"
            onClick={() => handleEnter()}
            disabled={!selectedId || entering}
            style={{
              flex: 2,
              opacity: selectedId ? 1 : 0.5,
            }}
          >
            {entering ? 'Entering...' : 'Enter World'}
          </button>
        </div>

        {/* Account and server */}
        <div className="flex gap-2 justify-center" style={{ flexWrap: 'wrap', marginTop: '0.75rem' }}>
          <button type="button" className="small" onClick={() => setOpen({ kind: 'password' })}>
            Change password
          </button>
          {serverAdmin && (
            <>
              <button type="button" className="small" onClick={() => setOpen({ kind: 'create' })}>
                Create world
              </button>
              <button type="button" className="small" onClick={() => setOpen({ kind: 'server' })}>
                Server
              </button>
            </>
          )}
        </div>

        {/* Hint */}
        <div
          className="text-muted text-sm"
          style={{ marginTop: '1rem', textAlign: 'center' }}
        >
          Double-click to enter directly
        </div>
      </div>

      {/* Styles */}
      <style>{`
        .universe-item:hover {
          background: var(--color-surface) !important;
        }
        .universe-item.selected:hover {
          background: var(--color-primary) !important;
        }
        .blink {
          animation: blink 1s step-end infinite;
        }
        @keyframes blink {
          50% { opacity: 0; }
        }
      `}</style>
    </div>
  )
}
