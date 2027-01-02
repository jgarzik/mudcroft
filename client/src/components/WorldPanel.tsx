import { useState, type FormEvent } from 'react'
import { api, messageOf, type World } from '../api'
import { useLoaded } from '../hooks/useLoaded'
import { Dialog } from './Dialog'
import { Row } from './Row'

interface Player {
  account_id: string
  username: string
}

interface Ban extends Player {
  reason: string
}

interface WorldPanelProps {
  world: World
  /** Its owner and the server's admins may delete a world */
  canDelete: boolean
  onDeleted: () => void
  onClose: () => void
}

/** Players and bans of one world, for its admins */
export function WorldPanel({ world, canDelete, onDeleted, onClose }: WorldPanelProps) {
  const base = `/universe/${world.id}`
  const players = useLoaded<Player[]>(`${base}/players`)
  const bans = useLoaded<Ban[]>(`${base}/bans`)

  const reload = () => {
    players.reload()
    bans.reload()
  }
  const kick = async (account_id: string, reason: string) => {
    await api('POST', `${base}/kick`, { account_id, reason })
    reload()
  }
  const ban = async (account_id: string, reason: string) => {
    await api('PUT', `${base}/bans/${account_id}`, { reason })
    reload()
  }
  const unban = async (account_id: string) => {
    await api('DELETE', `${base}/bans/${account_id}`)
    reload()
  }
  const reason = { label: 'Reason (the player sees it)' }

  return (
    <Dialog title={world.name} testId="world-panel" onClose={onClose}>
      <section data-testid="world-players">
        <h3>Playing now</h3>
        {players.error && <div role="alert" className="text-error text-sm">{players.error}</div>}
        <ul className="rows">
          {players.data?.map((player) => (
            <Row
              key={player.account_id}
              actions={[
                { label: 'Kick', input: reason, run: (why) => kick(player.account_id, why) },
                { label: 'Ban', input: reason, run: (why) => ban(player.account_id, why) },
              ]}
            >
              {player.username}
            </Row>
          ))}
          {players.data?.length === 0 && <li className="text-muted">Nobody</li>}
        </ul>
        <div className="text-sm text-muted">
          For someone who is not playing, type <code>ban &lt;player&gt;</code> in the game.
        </div>
      </section>
      <section data-testid="world-bans">
        <h3>Banned</h3>
        {bans.error && <div role="alert" className="text-error text-sm">{bans.error}</div>}
        <ul className="rows">
          {bans.data?.map((banned) => (
            <Row
              key={banned.account_id}
              actions={[{ label: 'Lift ban', run: () => unban(banned.account_id) }]}
            >
              {banned.username} <span className="text-sm text-muted">{banned.reason}</span>
            </Row>
          ))}
          {bans.data?.length === 0 && <li className="text-muted">Nobody</li>}
        </ul>
      </section>
      {canDelete && <DeleteSection id={world.id} onDeleted={onDeleted} />}
    </Dialog>
  )
}

function DeleteSection({ id, onDeleted }: { id: string; onDeleted: () => void }) {
  const [typed, setTyped] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  const submit = async (e: FormEvent) => {
    e.preventDefault()
    setBusy(true)
    try {
      await api('DELETE', `/universe/${id}`, { id: typed })
      onDeleted()
    } catch (err) {
      setError(messageOf(err))
      setBusy(false)
    }
  }

  return (
    <section>
      <h3>Delete this world</h3>
      <p className="text-sm text-muted">
        Everything in it goes, for good. Type <code>{id}</code> to confirm.
      </p>
      <form onSubmit={submit} className="flex gap-2">
        <input
          aria-label="The world's id"
          className="font-mono flex-1"
          value={typed}
          onChange={(e) => setTyped(e.target.value)}
        />
        <button type="submit" disabled={busy || typed !== id}>Delete world</button>
      </form>
      {error && <div role="alert" className="text-error text-sm">{error}</div>}
    </section>
  )
}
