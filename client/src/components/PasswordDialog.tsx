import { useState, type FormEvent } from 'react'
import { api, messageOf } from '../api'
import { setDeviceToken } from '../deviceToken'
import { useGameStore } from '../store/gameStore'
import { Dialog } from './Dialog'

interface NewLogin {
  token: string
  username: string
  device_token?: string
}

/** Change one's own password. Every other login of the account ends. */
export function PasswordDialog({ onClose }: { onClose: () => void }) {
  const [current, setCurrent] = useState('')
  const [next, setNext] = useState('')
  const [repeated, setRepeated] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const login = useGameStore((s) => s.login)

  const submit = async (e: FormEvent) => {
    e.preventDefault()
    if (next !== repeated) {
      setError('The new passwords differ')
      return
    }
    setBusy(true)
    const asked = useGameStore.getState().token
    try {
      const body = { current_password: current, new_password: next }
      const answer = await api<NewLogin>('POST', '/auth/password', body)
      // Logged out meanwhile: stay so
      if (useGameStore.getState().token !== asked) return
      setDeviceToken(answer.username, answer.device_token)
      // The game connection starts again with the new token
      login(answer.token, answer.username)
      onClose()
    } catch (err) {
      setError(messageOf(err))
      setBusy(false)
    }
  }

  return (
    <Dialog title="Change password" testId="password-dialog" onClose={onClose}>
      <form onSubmit={submit} className="flex flex-col gap-4">
        <label>
          Current password
          <input
            type="password"
            value={current}
            onChange={(e) => setCurrent(e.target.value)}
            autoComplete="current-password"
            required
          />
        </label>
        <label>
          New password
          <input
            type="password"
            value={next}
            onChange={(e) => setNext(e.target.value)}
            autoComplete="new-password"
            minLength={6}
            required
          />
        </label>
        <label>
          New password again
          <input
            type="password"
            value={repeated}
            onChange={(e) => setRepeated(e.target.value)}
            autoComplete="new-password"
            required
          />
        </label>
        {error && <div role="alert" className="text-error text-sm">{error}</div>}
        <div className="text-sm text-muted">Other devices will be logged out.</div>
        <button type="submit" disabled={busy}>Change password</button>
      </form>
    </Dialog>
  )
}
