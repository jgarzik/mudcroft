import { useState, type FormEvent, type ReactNode } from 'react'
import { messageOf } from '../api'

/** Something to do to a row's subject */
export interface RowAction {
  label: string
  /** Asked for before doing it: its placeholder, and how it is typed */
  input?: { label: string; type?: 'text' | 'password'; required?: boolean; minLength?: number }
  run: (text: string) => Promise<void>
}

/**
 * A line in a list with its actions. An action that needs a word first (a
 * reason, a password) asks for it below the line.
 */
export function Row({ children, actions }: { children: ReactNode; actions: RowAction[] }) {
  const [open, setOpen] = useState<RowAction | null>(null)
  const [text, setText] = useState('')
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)

  const run = async (action: RowAction, input: string) => {
    setBusy(true)
    setError(null)
    try {
      await action.run(input)
      setOpen(null)
    } catch (err) {
      setError(messageOf(err))
    } finally {
      setBusy(false)
    }
  }

  const choose = (action: RowAction) => {
    setError(null)
    setText('')
    if (action.input) setOpen(open?.label === action.label ? null : action)
    else void run(action, '')
  }

  const submit = (e: FormEvent) => {
    e.preventDefault()
    if (open) void run(open, text)
  }

  return (
    <li data-testid="admin-row">
      <div>{children}</div>
      <div className="flex gap-2">
        {actions.map((action) => (
          <button
            key={action.label}
            type="button"
            className="small"
            disabled={busy}
            onClick={() => choose(action)}
          >
            {action.label}
          </button>
        ))}
      </div>
      {open?.input && (
        <form onSubmit={submit}>
          <input
            type={open.input.type ?? 'text'}
            aria-label={open.input.label}
            placeholder={open.input.label}
            value={text}
            onChange={(e) => setText(e.target.value)}
            required={open.input.required}
            minLength={open.input.minLength}
            autoComplete="new-password"
            autoFocus
          />
          <button type="submit" className="small" disabled={busy}>{open.label} now</button>
        </form>
      )}
      {error && <div role="alert" className="text-error text-sm">{error}</div>}
    </li>
  )
}
