import { useState, type FormEvent } from 'react'
import { api, messageOf } from '../api'
import { Dialog } from './Dialog'

const SAMPLE_WORLD = { script: 'cave_adventure.lua', portal: '/rooms/cave-entrance' }

/** An id made from a world's name: "My World!" becomes "my-world" */
function idFrom(name: string): string {
  return name
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '-')
    .slice(0, 64)
    .replace(/^-+|-+$/g, '')
}

interface CreateWorldProps {
  onCreated: (id: string) => void
  onClose: () => void
}

/** Make a world, empty or with the sample adventure in it */
export function CreateWorldDialog({ onCreated, onClose }: CreateWorldProps) {
  const [name, setName] = useState('')
  // Follows the name until it is typed
  const [typedId, setTypedId] = useState<string | null>(null)
  const [sample, setSample] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const id = typedId ?? idFrom(name)

  const submit = async (e: FormEvent) => {
    e.preventDefault()
    setBusy(true)
    try {
      const world = { id, name, ...(sample ? SAMPLE_WORLD : {}) }
      const made = await api<{ id: string }>('POST', '/universe/create', world)
      onCreated(made.id)
    } catch (err) {
      setError(messageOf(err))
      setBusy(false)
    }
  }

  return (
    <Dialog title="Create a world" testId="create-world-dialog" onClose={onClose}>
      <form onSubmit={submit} className="flex flex-col gap-4">
        <label>
          Name
          <input value={name} onChange={(e) => setName(e.target.value)} maxLength={80} required />
        </label>
        <label>
          Id
          <input
            className="font-mono"
            value={id}
            onChange={(e) => setTypedId(e.target.value)}
            minLength={3}
            maxLength={64}
            required
          />
          <span className="text-sm text-muted">Lowercase letters, digits and hyphens. It cannot change later.</span>
        </label>
        <label className="check">
          <input type="checkbox" checked={sample} onChange={(e) => setSample(e.target.checked)} />
          Start with the sample adventure
        </label>
        {error && <div role="alert" className="text-error text-sm">{error}</div>}
        <button type="submit" disabled={busy}>{busy ? 'Creating...' : 'Create world'}</button>
      </form>
    </Dialog>
  )
}
