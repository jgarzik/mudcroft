import { useState } from 'react'
import { ThemeProvider } from './theme/ThemeProvider'
import { useGameStore } from './store/gameStore'
import { useWebSocket } from './hooks/useWebSocket'
import { AuthScreen } from './components/AuthScreen'
import { UniverseSelect } from './components/UniverseSelect'
import { Terminal } from './components/Terminal'
import { RoomPanel } from './components/RoomPanel'
import { StatusBar } from './components/StatusBar'
import { PaymentDialog } from './components/PaymentDialog'
import { PasswordDialog } from './components/PasswordDialog'

function GameScreen() {
  const { sendCommand, answerPayment } = useWebSocket()
  const logout = useGameStore((s) => s.logout)
  const leaveWorld = useGameStore((s) => s.leaveWorld)
  const username = useGameStore((s) => s.username)
  const [changingPassword, setChangingPassword] = useState(false)

  return (
    <div className="game-screen flex flex-col h-full">
      <PaymentDialog onAnswer={answerPayment} />
      {changingPassword && <PasswordDialog onClose={() => setChangingPassword(false)} />}
      {/* Header */}
      <header
        className="flex items-center justify-between gap-2"
        style={{
          flexWrap: 'wrap',
          padding: '0.5rem 1rem',
          borderBottom: 'var(--border-width) solid var(--color-border)',
          background: 'var(--color-surface)',
        }}
      >
        <span className="text-highlight">Mudcroft</span>
        <StatusBar />
        <div className="flex items-center gap-4">
          <span className="text-sm text-muted" data-testid="current-user">{username}</span>
          <button className="small" onClick={leaveWorld}>Worlds</button>
          <button className="small" onClick={() => setChangingPassword(true)}>Password</button>
          <button className="small" data-testid="logout" onClick={logout}>
            Logout
          </button>
        </div>
      </header>

      {/* Main Content */}
      <main className="game-layout">
        <RoomPanel onCommand={sendCommand} />
        <div>
          <Terminal onCommand={sendCommand} />
        </div>
      </main>
    </div>
  )
}

export function App() {
  const isAuthenticated = useGameStore((s) => s.isAuthenticated)
  const universe = useGameStore((s) => s.universe)
  const themeId = useGameStore((s) => s.themeId)

  let content
  if (!isAuthenticated) {
    content = <AuthScreen />
  } else if (!universe) {
    content = <UniverseSelect />
  } else {
    content = <GameScreen />
  }

  return <ThemeProvider themeId={themeId}>{content}</ThemeProvider>
}
