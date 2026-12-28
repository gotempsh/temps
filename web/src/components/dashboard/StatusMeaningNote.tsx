// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Info, X } from 'lucide-react'
import { useState } from 'react'
import { Button } from '@/components/ui/button'

/** localStorage key set once the note was dismissed in this browser. */
export const STATUS_MEANING_NOTE_KEY = 'temps-status-meaning-note-dismissed'

function wasDismissed(): boolean {
  try {
    return localStorage.getItem(STATUS_MEANING_NOTE_KEY) !== null
  } catch {
    // Storage can be unavailable (private mode, disabled): show the note
    // rather than crash; dismissing still hides it for this visit.
    return false
  }
}

/**
 * Said once on the project list: "Down" changed meaning. It used to cover an
 * app that answers but whose address is broken; that is now its own status,
 * so an operator who sees "Up · not reachable" knows it is not a mistake.
 */
export function StatusMeaningNote({ show }: { show: boolean }) {
  const [dismissed, setDismissed] = useState(wasDismissed)
  if (!show || dismissed) return null

  const dismiss = () => {
    setDismissed(true)
    try {
      localStorage.setItem(STATUS_MEANING_NOTE_KEY, '1')
    } catch {
      // Best effort: the note stays hidden for this visit.
    }
  }

  return (
    <div
      role="status"
      data-note="status-meaning"
      className="flex items-start gap-2 rounded-lg border px-3 py-2.5 text-sm"
    >
      <Info
        className="mt-0.5 size-4 shrink-0 text-muted-foreground"
        aria-hidden="true"
      />
      <p className="min-w-0 flex-1">
        <span className="font-medium">Down</span> now means the app does not
        answer. A route problem (DNS, a tunnel, a certificate) shows beside it
        as <span className="font-medium">not reachable</span>, and raises an
        alarm when an address that was reachable stops being so. An app that
        opens on your network without being public is{' '}
        <span className="font-medium">reachable on your network</span>. An app
        on a worker with a public address is still checked at that address.
      </p>
      <Button
        type="button"
        variant="ghost"
        size="icon"
        className="-my-1 size-7 shrink-0"
        onClick={dismiss}
        aria-label="Dismiss"
      >
        <X className="size-4" />
      </Button>
    </div>
  )
}
