import { useCallback, useEffect, useState } from 'react'
import { api, messageOf } from '../api'

interface Loaded<T> {
  data: T | null
  error: string | null
  /** Ask again, keeping what is shown until the answer */
  reload: () => void
}

/** What GET `path` answers, kept up to date with the path */
export function useLoaded<T>(path: string): Loaded<T> {
  const [answer, setAnswer] = useState<{ path: string; data: T | null; error: string | null }>({
    path,
    data: null,
    error: null,
  })
  const [asked, setAsked] = useState(0)

  useEffect(() => {
    // An answer that arrives after a newer question is dropped
    let stale = false
    api<T>('GET', path).then(
      (data) => !stale && setAnswer({ path, data, error: null }),
      (err) => !stale && setAnswer({ path, data: null, error: messageOf(err) }),
    )
    return () => {
      stale = true
    }
  }, [path, asked])

  const reload = useCallback(() => setAsked((n) => n + 1), [])
  return { data: answer.data, error: answer.error, reload }
}
