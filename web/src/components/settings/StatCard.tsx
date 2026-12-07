// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Skeleton } from '@/components/ui/skeleton'

/**
 * One counter on a status page. `undefined` renders its own skeleton, so a
 * page can show its layout before the first poll answers; `warn` turns the
 * card amber once the count is above zero.
 */
export function StatCard({
  label,
  value,
  warn,
  description,
}: {
  label: string
  value: number | undefined
  warn?: boolean
  description?: string
}) {
  return (
    <div
      className={`rounded-lg border p-4 ${warn && value ? 'border-amber-400 bg-amber-50 dark:bg-amber-950/30' : 'bg-card'}`}
    >
      <p className="text-xs font-medium text-muted-foreground uppercase tracking-wide">
        {label}
      </p>
      {value === undefined ? (
        <Skeleton className="mt-2 h-7 w-20" />
      ) : (
        <p
          className={`mt-1 text-2xl font-semibold tabular-nums ${warn && value > 0 ? 'text-amber-700 dark:text-amber-400' : ''}`}
        >
          {value.toLocaleString()}
        </p>
      )}
      {description && (
        <p className="mt-1 text-xs text-muted-foreground">{description}</p>
      )}
    </div>
  )
}
