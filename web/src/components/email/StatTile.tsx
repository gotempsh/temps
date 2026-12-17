// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { cn } from '@/lib/utils'

/**
 * One count in a strip of email totals (`<dl>` cell). With `onClick` it
 * becomes a toggle that filters the list below it.
 */
export function StatTile({
  label,
  value,
  rate,
  onClick,
  pressed,
  className,
}: {
  label: string
  value: number
  rate?: number | null
  onClick?: () => void
  pressed?: boolean
  className?: string
}) {
  const body = (
    <>
      <dt className="truncate text-sm text-muted-foreground">{label}</dt>
      <dd className="flex items-baseline gap-2">
        <span className="text-2xl font-semibold tabular-nums">
          {value.toLocaleString()}
        </span>
        {rate != null && (
          <span className="text-sm text-muted-foreground tabular-nums">
            {rate > 0 && rate < 1 ? '<1' : Math.round(rate)}%
          </span>
        )}
      </dd>
    </>
  )
  if (!onClick) {
    return (
      <div className={cn('min-w-0 space-y-1 bg-background p-4', className)}>
        {body}
      </div>
    )
  }
  return (
    <div className={cn('min-w-0 bg-background', className)}>
      <button
        type="button"
        aria-pressed={pressed ?? false}
        onClick={onClick}
        className={cn(
          'w-full space-y-1 p-4 text-left transition-colors hover:bg-muted/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-inset',
          pressed && 'bg-muted'
        )}
      >
        {body}
      </button>
    </div>
  )
}
