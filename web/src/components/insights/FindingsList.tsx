// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The plain sentences a report leads with, most important first. */
export function FindingsList({
  findings,
  label = 'Findings',
}: {
  findings: string[]
  label?: string
}) {
  if (findings.length === 0) return null
  return (
    <ul
      aria-label={label}
      className="space-y-1.5 rounded-md border bg-muted/20 p-4 text-sm"
    >
      {findings.map((finding, i) => (
        <li key={i} className="flex gap-2">
          <span
            aria-hidden
            className="mt-2 size-1.5 shrink-0 rounded-full bg-primary"
          />
          <span>{finding}</span>
        </li>
      ))}
    </ul>
  )
}
