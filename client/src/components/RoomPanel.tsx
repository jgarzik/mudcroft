import { useState } from 'react'
import playerArt from '../assets/scene/player.webp'
import creatureArt from '../assets/scene/creature.webp'
import objectArt from '../assets/scene/object.webp'
import { useGameStore } from '../store/gameStore'
import type { RoomData, SceneEntity } from '../types/messages'
import './RoomPanel.css'

const fallbackArt = { player: playerArt, creature: creatureArt, object: objectArt }
const pageSize = 6
const directions = new Set(['north', 'south', 'east', 'west', 'up', 'down'])

function imageUrl(hash?: string) {
  return hash && /^[a-f0-9]{64}$/.test(hash) ? `/images/${hash}` : undefined
}

function SceneImage({ src, fallback, className }: { src?: string; fallback?: string; className: string }) {
  const [failed, setFailed] = useState(false)
  const image = failed ? fallback : src || fallback
  return image && <img className={className} src={image} alt="" onError={() => setFailed(true)} />
}

function RoomScene({ room, self }: { room: RoomData; self: string | null }) {
  const [page, setPage] = useState(0)
  const [inspected, setInspected] = useState<string | null>(null)
  const entities = room.entities ?? []
  const pageCount = Math.ceil(entities.length / pageSize)
  const visiblePage = Math.max(0, Math.min(page, pageCount - 1))
  const visible = entities.slice(visiblePage * pageSize, (visiblePage + 1) * pageSize)
  const selected = visible.find((entity) => entity.id === inspected)

  function label(entity: SceneEntity) {
    return entity.id === self ? `${entity.name} (you)` : entity.name
  }

  return (
    <div className="room-scene" role="group" aria-label={`Scene in ${room.name}`}>
      <SceneImage key={room.image_hash} src={imageUrl(room.image_hash)} className="scene-backdrop" />
      <div className="scene-foreground">
        {visible.map((entity) => (
          <button
            key={entity.id}
            className={`scene-token scene-token--${entity.kind}`}
            type="button"
            title={label(entity)}
            aria-label={label(entity)}
            aria-pressed={selected?.id === entity.id}
            onClick={() => setInspected(selected?.id === entity.id ? null : entity.id)}
          >
            <SceneImage
              key={entity.image_hash}
              src={imageUrl(entity.image_hash)}
              fallback={fallbackArt[entity.kind]}
              className="scene-sprite"
            />
            <span className="scene-token-label">{label(entity)}</span>
          </button>
        ))}
      </div>
      {selected && (
        <div className="scene-selection" role="status">
          <strong>{label(selected)}</strong>
          {selected.description && <p>{selected.description}</p>}
        </div>
      )}
      {pageCount > 1 && (
        <nav className="scene-pages" aria-label="Scene occupants">
          <button type="button" aria-label="Previous occupants" disabled={visiblePage === 0}
            onClick={() => setPage(visiblePage - 1)}>‹</button>
          <span>{visiblePage + 1} / {pageCount}</span>
          <button type="button" aria-label="Next occupants" disabled={visiblePage === pageCount - 1}
            onClick={() => setPage(visiblePage + 1)}>›</button>
        </nav>
      )}
    </div>
  )
}

function ArtEditor({ room, onCommand }: { room: RoomData; onCommand: (text: string) => void }) {
  const tools = useGameStore((s) => s.artTools)
  const connected = useGameStore((s) => s.connectionStatus === 'connected')
  const [subject, setSubject] = useState('')
  const [notes, setNotes] = useState('')
  const [reference, setReference] = useState(false)
  if (!tools.room) return null

  const sprite = room.entities.find((entity) => entity.id === subject)
  const subjectMissing = subject !== '' && !sprite
  const canReference = tools.sprite && Boolean(sprite ? sprite.image_hash : room.image_hash)
  const pending = subject ? sprite?.image_pending : room.image_pending
  const canGenerate = connected && !subjectMissing && !pending
  return (
    <details className="room-art">
      <summary>Art studio</summary>
      <form onSubmit={(event) => {
        event.preventDefault()
        if (!canGenerate) return
        const verb = sprite ? `spriteart ${sprite.id}` : 'roomart'
        onCommand([verb, reference && canReference ? '--reference' : '', notes.trim()].filter(Boolean).join(' '))
      }}>
        {tools.sprite && (room.entities.length > 0 || subjectMissing) && (
          <label>
            Subject
            <select value={subject} onChange={(event) => {
              setSubject(event.target.value)
              setReference(false)
            }}>
              <option value="">Room background</option>
              {subjectMissing && <option value={subject} disabled>Subject has left the room</option>}
              {room.entities.map((entity) => <option key={entity.id} value={entity.id}>{entity.name}</option>)}
            </select>
          </label>
        )}
        <label>
          Art direction
          <input value={notes} onChange={(event) => setNotes(event.target.value)}
            maxLength={500} placeholder="Optional, e.g. warm lantern light" />
        </label>
        {canReference && !subjectMissing && (
          <label className="room-art-reference">
            <input type="checkbox" checked={reference} onChange={(event) => setReference(event.target.checked)} />
            Use current art as a reference
          </label>
        )}
        <button type="submit" disabled={!canGenerate}>
          {pending ? 'Generating…' : subject ? 'Generate sprite' : 'Generate background'}
        </button>
      </form>
    </details>
  )
}

export function RoomPanel({ onCommand }: { onCommand: (text: string) => void }) {
  const room = useGameStore((s) => s.currentRoom)
  const self = useGameStore((s) => s.playerId)
  if (!room) {
    return (
      <div className="room-panel panel flex items-center justify-center">
        <p className="text-muted text-sm">No location data yet. Try typing “look”.</p>
      </div>
    )
  }

  return (
    <section className="room-panel panel" aria-labelledby="current-room-name">
      <RoomScene key={room.id} room={room} self={self} />
      <div className="room-details">
        <h2 id="current-room-name" data-testid="room-name" className="text-lg text-highlight">
          {room.name}
        </h2>
        {room.image_pending && <p className="text-muted text-sm" role="status">Painting the room…</p>}
        <p data-testid="room-description" className="room-description">{room.description}</p>
        {room.exits.length > 0 && (
          <nav className="room-exits" aria-label="Room exits" data-testid="room-exits">
            <span className="text-sm text-muted">Exits</span>
            {room.exits.map((exit) => directions.has(exit)
              ? <button type="button" key={exit} onClick={() => onCommand(exit)}>{exit}</button>
              : <span key={exit}>{exit}</span>)}
          </nav>
        )}
        <ArtEditor key={room.id} room={room} onCommand={onCommand} />
        {room.contents.length > 0 && (
          <p className="room-contents">
            <span className="text-sm text-muted">You see </span>
            <span data-testid="room-contents">{room.contents.join(', ')}</span>
          </p>
        )}
      </div>
    </section>
  )
}
