import { useGameStore } from './store/gameStore'

/** What the server answered instead of doing what was asked */
export class ApiError extends Error {
  readonly status: number

  constructor(status: number, message: string) {
    super(message)
    this.status = status
  }
}

/**
 * Call the server as the logged-in account. A login that has ended (the
 * password changed elsewhere, a ban) leads back to the login screen.
 */
export async function api<T = void>(method: string, path: string, body?: unknown): Promise<T> {
  const { token } = useGameStore.getState()
  const response = await fetch(path, {
    method,
    headers: {
      Authorization: `Bearer ${token}`,
      ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  const text = await response.text()
  if (!response.ok) {
    // An answer to an older token says nothing about the present one
    const store = useGameStore.getState()
    if (response.status === 401 && store.token === token) store.endLogin()
    throw new ApiError(response.status, errorText(text) ?? `The server answered ${response.status}`)
  }
  return (text ? JSON.parse(text) : undefined) as T
}

function errorText(body: string): string | undefined {
  try {
    return JSON.parse(body).error
  } catch {
    return undefined
  }
}

/** A failure as shown to the player */
export function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : 'An error occurred'
}

/** An access level, least first (the server's order) */
const LEVELS = ['player', 'builder', 'wizard', 'admin', 'owner']

/** Whether a level the server reported lets its holder administer */
export function canAdmin(level: string): boolean {
  return LEVELS.indexOf(level) >= LEVELS.indexOf('admin')
}

/** A universe in the list, with the caller's level there */
export interface World {
  id: string
  name: string
  access_level: string
}
