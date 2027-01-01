// Server → Client messages (match websocket.rs)
export type ServerMessage =
  | { type: 'welcome'; player_id: string; theme_id: string; room_art: boolean; sprite_art: boolean }
  | { type: 'output'; text: string }
  | ({ type: 'room' } & RoomData)
  | { type: 'room_scene'; scene: RoomData | null }
  | ({ type: 'status' } & PlayerStatus)
  | { type: 'error'; message: string }
  | { type: 'echo'; command: string }
  | { type: 'replaced'; message: string }
  | { type: 'kicked'; message: string }
  | { type: 'confirm'; id: string; text: string; amount: number }

// Client → Server messages
export type ClientMessage =
  | { type: 'command'; text: string }
  | { type: 'ping' }
  | { type: 'subscribe_scene' }
  | { type: 'confirm'; id: string; accept: boolean }

// The player's own numbers
export interface PlayerStatus {
  hp: number
  max_hp: number
  xp: number
  credits: number
}

// A payment the player is asked to confirm
export interface PaymentRequest {
  id: string
  text: string
  amount: number
}

// Room data structure for state
export interface RoomData {
  id: string
  name: string
  description: string
  exits: string[]
  contents: string[]
  image_hash?: string
  image_pending: boolean
  entities: SceneEntity[]
}

export interface SceneEntity {
  id: string
  name: string
  description?: string
  kind: 'player' | 'creature' | 'object'
  image_hash?: string
  image_pending: boolean
}

// Terminal message for display
export interface TerminalMessage {
  id: string
  text: string
  timestamp: number
  type: 'output' | 'command' | 'error' | 'system'
}
