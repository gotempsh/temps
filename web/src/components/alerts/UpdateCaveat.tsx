// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { AlertTriangle } from 'lucide-react'

const DOCS_LINK = /(https:\/\/temps\.sh\/docs\/[^\s]*[^\s.,;:])/

/**
 * What the server says an update of this installation interrupts. A link to
 * the documentation in it, such as the setup that avoids the interruption,
 * opens in a new tab.
 */
export function UpdateCaveat({ caveat }: { caveat: string }) {
  return (
    <p className="flex gap-2 rounded border border-amber-300 bg-amber-50 p-2 text-sm text-amber-900 dark:border-amber-900/50 dark:bg-amber-950/30 dark:text-amber-200">
      <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0" />
      <span className="min-w-0 break-words">
        {caveat.split(DOCS_LINK).map((part, index) =>
          // Splitting on a captured group puts the links at the odd places.
          index % 2 === 1 ? (
            <a
              key={index}
              href={part}
              target="_blank"
              rel="noopener noreferrer"
              className="underline underline-offset-2"
            >
              {part}
            </a>
          ) : (
            part
          )
        )}
      </span>
    </p>
  )
}
