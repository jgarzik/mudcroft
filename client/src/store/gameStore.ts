import { create } from 'zustand'
import { persist } from 'zustand/middleware'
import type { PaymentRequest, PlayerStatus, RoomData, TerminalMessage } from '../types/messages'
import { DEFAULT_THEME_ID } from '../theme/themeRegistry'
import { getDeviceToken, removeDeviceToken } from '../deviceToken'

export type ConnectionStatus = 'disconnected' | 'connecting' | 'connected' | 'error'

interface AuthState {
  token: string | null
  username: string | null
  universe: string | null
  isAuthenticated: boolean
  /** Why the player is at the login screen, if not by their own choice */
  loginNotice: string | null
}

interface GameState {
  messages: TerminalMessage[]
  currentRoom: RoomData | null
  status: PlayerStatus | null
  connectionStatus: ConnectionStatus
  playerId: string | null
  themeId: string
  artTools: { room: boolean; sprite: boolean }
  // Payment prompts waiting for an answer, oldest first (not persisted)
  pendingPayments: PaymentRequest[]
}

interface GameActions {
  // Auth
  login: (token: string, username: string) => void
  setUniverse: (universe: string) => void
  logout: () => void
  /** The server no longer accepts this login */
  endLogin: () => void
  /** Back to the list of worlds */
  leaveWorld: () => void

  // Game
  addMessage: (text: string, type: TerminalMessage['type']) => void
  setRoom: (room: RoomData | null) => void
  setStatus: (status: PlayerStatus | null) => void
  setConnectionStatus: (status: ConnectionStatus) => void
  setPlayerId: (id: string) => void
  setThemeId: (id: string) => void
  setArtTools: (room: boolean, sprite: boolean) => void
  addPendingPayment: (payment: PaymentRequest) => void
  removePendingPayment: (id: string) => void
  clearPendingPayments: () => void
  clearMessages: () => void
}

type GameStore = AuthState & GameState & GameActions

const LOGGED_OUT: AuthState = {
  token: null,
  username: null,
  universe: null,
  isAuthenticated: false,
  loginNotice: null,
}

/** Nothing of a world is left when the player is in none */
const NO_GAME: GameState = {
  messages: [],
  currentRoom: null,
  status: null,
  connectionStatus: 'disconnected',
  playerId: null,
  themeId: DEFAULT_THEME_ID,
  artTools: { room: false, sprite: false },
  pendingPayments: [],
}

let messageIdCounter = 0

export const useGameStore = create<GameStore>()(
  persist(
    (set, get) => ({
      ...LOGGED_OUT,
      ...NO_GAME,

      // Auth actions
      login: (token, username) =>
        set({ token, username, isAuthenticated: true, loginNotice: null }),

      setUniverse: (universe) =>
        set({ universe }),

      logout: () => {
        // End the session on the server too, revoking this device's token
        const { token, username } = get()
        if (token && username) {
          const device_token = getDeviceToken(username)
          fetch('/auth/logout', {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ token, device_token }),
          }).catch(() => {
            // Logged out locally either way
          })
          removeDeviceToken(username)
        }
        set({ ...LOGGED_OUT, ...NO_GAME })
      },

      endLogin: () =>
        set({ ...LOGGED_OUT, ...NO_GAME, loginNotice: 'Your login has ended. Log in again.' }),

      leaveWorld: () =>
        set({ universe: null, ...NO_GAME }),

      // Game actions
      addMessage: (text, type) =>
        set((state) => ({
          messages: [
            ...state.messages,
            {
              id: `msg-${++messageIdCounter}`,
              text,
              timestamp: Date.now(),
              type,
            },
          ],
        })),

      setRoom: (room) =>
        set({ currentRoom: room }),

      setStatus: (status) =>
        set({ status }),

      setConnectionStatus: (status) =>
        set({ connectionStatus: status }),

      setPlayerId: (id) =>
        set({ playerId: id }),

      setThemeId: (id) =>
        set({ themeId: id }),
      setArtTools: (room, sprite) =>
        set({ artTools: { room, sprite } }),

      addPendingPayment: (payment) =>
        set((state) => ({ pendingPayments: [...state.pendingPayments, payment] })),

      removePendingPayment: (id) =>
        set((state) => ({ pendingPayments: state.pendingPayments.filter((p) => p.id !== id) })),

      clearPendingPayments: () =>
        set({ pendingPayments: [] }),

      clearMessages: () =>
        set({ messages: [] }),
    }),
    {
      name: 'mudcroft-storage',
      partialize: (state) => ({
        token: state.token,
        username: state.username,
        isAuthenticated: state.isAuthenticated,
      }),
    }
  )
)
