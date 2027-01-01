import { useState } from 'react'
import { api, messageOf } from '../api'
import { useLoaded } from '../hooks/useLoaded'
import { Dialog } from './Dialog'
import { Row } from './Row'

interface Settings {
  registration: 'open' | 'closed'
}

interface AccountPage {
  accounts: {
    id: string
    username: string
    access_level: string
    /** The reason of a ban from the server; null without one */
    banned: string | null
  }[]
  more: boolean
}

const PAGE = 50

/** Accounts and settings of the whole server, for global admins */
export function ServerPanel({ onClose }: { onClose: () => void }) {
  return (
    <Dialog title="Server" testId="server-panel" onClose={onClose}>
      <RegistrationSection />
      <AccountsSection />
    </Dialog>
  )
}

function RegistrationSection() {
  const { data, error, reload } = useLoaded<Settings>('/admin/settings')
  const [failed, setFailed] = useState<string | null>(null)
  const open = data?.registration === 'open'

  const toggle = async () => {
    setFailed(null)
    try {
      await api('PUT', '/admin/settings', { registration: open ? 'closed' : 'open' })
      reload()
    } catch (err) {
      setFailed(messageOf(err))
    }
  }

  return (
    <section>
      <h3>Registration</h3>
      <label className="check">
        <input type="checkbox" checked={open} disabled={!data} onChange={toggle} />
        Anyone can create an account
      </label>
      {(failed ?? error) && <div role="alert" className="text-error text-sm">{failed ?? error}</div>}
    </section>
  )
}

function AccountsSection() {
  const [query, setQuery] = useState('')
  const [offset, setOffset] = useState(0)
  const path = `/admin/accounts?offset=${offset}&query=${encodeURIComponent(query)}`
  const { data, error, reload } = useLoaded<AccountPage>(path)

  const act = (method: string, id: string, what: string, body?: unknown) => async () => {
    await api(method, `/admin/accounts/${id}/${what}`, body)
    reload()
  }

  return (
    <section>
      <h3>Accounts</h3>
      <input
        type="search"
        aria-label="Find an account"
        placeholder="Find an account"
        className="w-full"
        value={query}
        onChange={(e) => {
          setQuery(e.target.value)
          setOffset(0)
        }}
      />
      {error && <div role="alert" className="text-error text-sm">{error}</div>}
      <ul className="rows">
        {data?.accounts.map((account) => (
          <Row
            key={account.id}
            actions={[
              {
                label: 'Reset password',
                input: { label: 'New password', type: 'password', required: true, minLength: 6 },
                run: (password) => act('POST', account.id, 'password', { new_password: password })(),
              },
              account.banned === null
                ? {
                    label: 'Ban',
                    input: { label: 'Reason (the player sees it)' },
                    run: (reason) => act('PUT', account.id, 'ban', { reason })(),
                  }
                : { label: 'Lift ban', run: act('DELETE', account.id, 'ban') },
            ]}
          >
            {account.username}{' '}
            <span className="text-sm text-muted">
              {account.access_level !== 'player' && account.access_level}
              {account.banned !== null && ` banned${account.banned && `: ${account.banned}`}`}
            </span>
          </Row>
        ))}
        {data?.accounts.length === 0 && <li className="text-muted">No account matches</li>}
      </ul>
      {(offset > 0 || data?.more) && (
        <div className="flex gap-2 justify-between">
          <button type="button" className="small" disabled={offset === 0} onClick={() => setOffset(offset - PAGE)}>
            Previous
          </button>
          <button type="button" className="small" disabled={!data?.more} onClick={() => setOffset(offset + PAGE)}>
            Next
          </button>
        </div>
      )}
    </section>
  )
}
