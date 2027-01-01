import { useGameStore } from '../store/gameStore'
import './StatusBar.css'

const LOW_HEALTH = 0.3

/** The player's own numbers, as last sent by the server */
export function StatusBar() {
  const status = useGameStore((s) => s.status)
  if (!status) return null

  const share = Math.max(0, Math.min(1, status.hp / Math.max(status.max_hp, 1)))
  return (
    <div className="status-bar text-sm" role="group" aria-label="Your status" data-testid="status-bar">
      <div
        className={`status-health ${share <= LOW_HEALTH ? 'status-health--low' : ''}`}
        role="meter"
        aria-label="Health"
        aria-valuemin={0}
        aria-valuemax={status.max_hp}
        aria-valuenow={status.hp}
      >
        <div className="status-health-fill" style={{ width: `${share * 100}%` }} />
        <span data-testid="status-hp">{status.hp} / {status.max_hp} HP</span>
      </div>
      <span data-testid="status-xp">{status.xp} XP</span>
      <span data-testid="status-credits">{status.credits} credits</span>
    </div>
  )
}
