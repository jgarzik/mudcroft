import { useEffect, useRef, useCallback } from 'react'
import { useGameStore } from '../store/gameStore'
import type { ServerMessage, ClientMessage } from '../types/messages'

// How long a payment request stays open on the server
const PAYMENT_DEADLINE_MS = 60_000
const WS_URL = `${window.location.protocol === 'https:' ? 'wss:' : 'ws:'}//${window.location.host}/ws`
const PING_INTERVAL = 30000
const RECONNECT_BASE_DELAY = 1000
// After a restart the server waits 30 s for its players to come back
const RECONNECT_MAX_DELAY = 10000

export function useWebSocket() {
  const wsRef = useRef<WebSocket | null>(null)
  const pingIntervalRef = useRef<number | null>(null)
  const reconnectTimeoutRef = useRef<number | null>(null)
  const reconnectDelayRef = useRef(RECONNECT_BASE_DELAY)
  // Set when the server ends the session on purpose: a newer connection
  // replaced it (reconnecting would evict that one in turn), or a kick
  const endedRef = useRef(false)

  const {
    token,
    universe,
    isAuthenticated,
    setConnectionStatus,
    addMessage,
    setRoom,
    setStatus,
    setPlayerId,
    setThemeId,
    setArtTools,
    addPendingPayment,
    removePendingPayment,
    clearPendingPayments,
  } = useGameStore()

  const cleanup = useCallback(() => {
    if (pingIntervalRef.current) {
      clearInterval(pingIntervalRef.current)
      pingIntervalRef.current = null
    }
    if (reconnectTimeoutRef.current) {
      clearTimeout(reconnectTimeoutRef.current)
      reconnectTimeoutRef.current = null
    }
    const ws = wsRef.current
    if (ws) {
      // Closed on purpose: its close event must not reconnect it
      ws.onopen = ws.onmessage = ws.onerror = ws.onclose = null
      ws.close()
      wsRef.current = null
      // Prompts belong to that session
      clearPendingPayments()
    }
  }, [clearPendingPayments])

  const handleMessage = useCallback((event: MessageEvent) => {
    try {
      const msg: ServerMessage = JSON.parse(event.data)

      switch (msg.type) {
        case 'welcome': {
          // A gateway sends a new welcome after failover on the same socket.
          const subscription: ClientMessage = { type: 'subscribe_scene' }
          if (wsRef.current?.readyState === WebSocket.OPEN) {
            wsRef.current.send(JSON.stringify(subscription))
          }
          setPlayerId(msg.player_id)
          setThemeId(msg.theme_id)
          setArtTools(msg.room_art, msg.sprite_art)
          addMessage(`Welcome! Your player ID: ${msg.player_id}`, 'system')
          break
        }

        case 'output':
          addMessage(msg.text, 'output')
          break

        case 'room':
          setRoom(msg)
          break

        case 'room_scene':
          setRoom(msg.scene)
          break

        case 'status':
          setStatus({ hp: msg.hp, max_hp: msg.max_hp, xp: msg.xp, credits: msg.credits })
          break

        case 'error':
          addMessage(msg.message, 'error')
          break

        case 'echo':
          addMessage(`> ${msg.command}`, 'command')
          break

        case 'replaced':
        case 'kicked':
          endedRef.current = true
          addMessage(msg.message, 'system')
          break

        case 'confirm':
          addMessage(msg.text, 'system')
          addPendingPayment({ id: msg.id, text: msg.text, amount: msg.amount })
          // The server lets a minute pass before the request expires
          window.setTimeout(() => removePendingPayment(msg.id), PAYMENT_DEADLINE_MS)
          break
      }
    } catch (err) {
      console.error('Failed to parse WebSocket message:', err)
    }
  }, [addMessage, setRoom, setStatus, setPlayerId, setThemeId, setArtTools, addPendingPayment, removePendingPayment])

  const connect = useCallback(() => {
    if (!token || !universe || !isAuthenticated) return

    cleanup()
    endedRef.current = false
    setConnectionStatus('connecting')

    const ws = new WebSocket(`${WS_URL}?token=${encodeURIComponent(token)}&universe=${encodeURIComponent(universe)}`)
    wsRef.current = ws

    ws.onopen = () => {
      setConnectionStatus('connected')
      reconnectDelayRef.current = RECONNECT_BASE_DELAY
      addMessage('Connected to server', 'system')

      // Start ping interval
      pingIntervalRef.current = window.setInterval(() => {
        if (ws.readyState === WebSocket.OPEN) {
          const ping: ClientMessage = { type: 'ping' }
          ws.send(JSON.stringify(ping))
        }
      }, PING_INTERVAL)
    }

    ws.onmessage = handleMessage

    ws.onerror = () => {
      setConnectionStatus('error')
    }

    ws.onclose = () => {
      setConnectionStatus('disconnected')
      // Prompts belong to that session
      clearPendingPayments()
      addMessage('Disconnected from server', 'system')

      // Schedule reconnect with exponential backoff, unless the server
      // ended the session
      if (!endedRef.current && isAuthenticated && token && universe) {
        reconnectTimeoutRef.current = window.setTimeout(() => {
          reconnectDelayRef.current = Math.min(
            reconnectDelayRef.current * 2,
            RECONNECT_MAX_DELAY
          )
          connect()
        }, reconnectDelayRef.current)
      }
    }
  }, [token, universe, isAuthenticated, cleanup, setConnectionStatus, addMessage, handleMessage, clearPendingPayments])

  const sendCommand = useCallback((text: string) => {
    if (wsRef.current?.readyState === WebSocket.OPEN) {
      const msg: ClientMessage = { type: 'command', text }
      wsRef.current.send(JSON.stringify(msg))
    }
  }, [])

  /** Answer the payment prompt (the dialog's buttons) */
  const answerPayment = useCallback((id: string, accept: boolean) => {
    if (wsRef.current?.readyState === WebSocket.OPEN) {
      const msg: ClientMessage = { type: 'confirm', id, accept }
      wsRef.current.send(JSON.stringify(msg))
    }
    removePendingPayment(id)
  }, [removePendingPayment])

  const disconnect = useCallback(() => {
    cleanup()
    setConnectionStatus('disconnected')
  }, [cleanup, setConnectionStatus])

  // Connect when authenticated and universe selected
  useEffect(() => {
    if (isAuthenticated && token && universe) {
      connect()
    } else {
      disconnect()
    }

    return cleanup
  }, [isAuthenticated, token, universe, connect, disconnect, cleanup])

  return { sendCommand, answerPayment, disconnect }
}
