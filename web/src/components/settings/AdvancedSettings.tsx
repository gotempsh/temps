// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ChevronRight } from 'lucide-react'
import { useEffect, useRef, type ReactNode } from 'react'

/**
 * The settings of a page that most readers never change, folded under one
 * "Advanced" row that names what is inside.
 *
 * Folding never hides a decision someone made: it opens on its own when a
 * setting inside differs from its default (`set`), and the row keeps saying
 * how many do once it is closed again. It also opens for a link to a setting
 * inside (`useScrollToLinkedSection`) and for a field the browser refuses on
 * submit, which could not be shown or focused while folded.
 */
export function AdvancedSettings({
  summary,
  set = 0,
  open = false,
  children,
}: {
  /** What is inside, as a short list: "Request timeouts, stop timeout". */
  summary: string
  /** How many of the settings inside differ from their default. */
  set?: number
  /** A setting inside needs the reader now, such as one with an error. */
  open?: boolean
  children: ReactNode
}) {
  const fold = useRef<HTMLDetailsElement>(null)
  const hasSet = set > 0
  // The element is the reader's to open and close; it is only ever opened
  // for them, never closed. Each reason opens it when it appears, so an
  // error shows even in a fold the reader closed over a setting they set.
  useEffect(() => {
    if ((open || hasSet) && fold.current) fold.current.open = true
  }, [open, hasSet])
  return (
    <details
      ref={fold}
      data-advanced-settings=""
      className="group/advanced"
      // `invalid` does not bubble; captured here, the fold is open before
      // the browser tries to focus the field it refused.
      onInvalidCapture={(event) => {
        event.currentTarget.open = true
      }}
    >
      <summary className="flex cursor-pointer list-none flex-wrap items-center gap-x-2 gap-y-0.5 rounded-lg border bg-card px-4 py-3 text-sm hover:bg-muted/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring [&::-webkit-details-marker]:hidden">
        <ChevronRight
          aria-hidden="true"
          className="size-4 shrink-0 text-muted-foreground transition-transform group-open/advanced:rotate-90"
        />
        <span className="font-medium">Advanced</span>
        <span className="min-w-0 flex-1 basis-40 text-muted-foreground">
          {summary}
        </span>
        {set > 0 && (
          <span
            data-advanced-set=""
            className="shrink-0 text-xs text-muted-foreground"
          >
            {set} set
          </span>
        )}
      </summary>
      <div className="mt-3 space-y-3">{children}</div>
    </details>
  )
}
