import { useEffect, useId, useRef, type ReactNode } from 'react'
import './Dialog.css'

interface DialogProps {
  title: string
  testId: string
  onClose: () => void
  children: ReactNode
}

/**
 * A window over the page. The browser's own modal dialog keeps the focus
 * inside and closes on Escape.
 */
export function Dialog({ title, testId, onClose, children }: DialogProps) {
  const ref = useRef<HTMLDialogElement>(null)
  const titleId = useId()

  useEffect(() => {
    const dialog = ref.current
    dialog?.showModal()
    return () => dialog?.close()
  }, [])

  return (
    <dialog
      ref={ref}
      className="dialog panel"
      data-testid={testId}
      aria-labelledby={titleId}
      onCancel={(e) => {
        e.preventDefault()
        onClose()
      }}
    >
      <header className="flex items-center justify-between gap-4">
        <h2 id={titleId} className="text-highlight text-lg">{title}</h2>
        <button type="button" className="small" onClick={onClose}>Close</button>
      </header>
      {children}
    </dialog>
  )
}
