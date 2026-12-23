// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ReactNode } from 'react'
import { ChevronLeft } from 'lucide-react'
import { Link } from 'react-router'
import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import { AnalyticsBreakdownRow } from './AnalyticsBreakdownRow'
import { OVERVIEW_ROWS } from './useBreakdown'

export interface BreakdownListRow {
  key: string
  label: string
  icon: ReactNode
  count: number
  percentage: number
  subtitle?: string
  /** Drill into the value inside the panel. */
  onClick?: () => void
  /** Open the value's own page; the row is a real link. */
  href?: string
}

/** Five skeleton rows shaped like `AnalyticsBreakdownRow`. */
export function BreakdownListSkeleton() {
  return (
    <div className="space-y-1" aria-busy="true">
      {Array.from({ length: OVERVIEW_ROWS }, (_, i) => (
        <div key={i} className="space-y-1 px-1 py-1.5">
          <div className="flex items-center justify-between gap-3">
            <Skeleton className="h-4 w-2/5" />
            <Skeleton className="h-4 w-16" />
          </div>
          <Skeleton className="h-1 w-full rounded-full" />
        </div>
      ))}
    </div>
  )
}

/**
 * The body of an overview panel: loading, failed (with Retry), empty in one
 * line, or at most five ranked rows.
 */
export function BreakdownList({
  noun,
  isLoading,
  isError,
  onRetry,
  rows,
  emptyText,
  before,
  label,
}: {
  /** Plural noun for the states: "channels". */
  noun: string
  isLoading: boolean
  isError: boolean
  onRetry: () => void
  rows: BreakdownListRow[]
  emptyText?: ReactNode
  /** A line above the rows, such as a drill-down's back button. */
  before?: ReactNode
  /** Accessible name of the list of rows. */
  label?: string
}) {
  let body: ReactNode
  if (isLoading) {
    body = <BreakdownListSkeleton />
  } else if (isError) {
    body = (
      <div className="flex items-center justify-between gap-3 px-1 py-2 text-sm text-muted-foreground">
        <span>Couldn&apos;t load {noun}.</span>
        <Button variant="outline" size="sm" onClick={onRetry}>
          Retry
        </Button>
      </div>
    )
  } else if (rows.length === 0) {
    body = (
      <p className="px-1 py-2 text-sm text-muted-foreground">
        {emptyText ?? `No ${noun} in this range.`}
      </p>
    )
  } else {
    body = (
      <div role="list" aria-label={label ?? noun} className="space-y-1">
        {rows.slice(0, OVERVIEW_ROWS).map((row) => {
          const content = (
            <AnalyticsBreakdownRow
              label={row.label}
              icon={row.icon}
              count={row.count}
              percentage={row.percentage}
              subtitle={row.subtitle}
              onClick={row.href ? undefined : row.onClick}
            />
          )
          return row.href ? (
            <div key={row.key} role="listitem">
              <Link
                to={row.href}
                className="block rounded-md hover:bg-muted/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
              >
                {content}
              </Link>
            </div>
          ) : (
            <div key={row.key} role="listitem">
              {content}
            </div>
          )
        })}
      </div>
    )
  }
  return (
    <div className="min-w-0">
      {before}
      {body}
    </div>
  )
}

/** The first row of a drilled-in panel: back, then where the panel is. */
export function DrillBack({
  label,
  onBack,
  children,
}: {
  label: string
  onBack: () => void
  children: ReactNode
}) {
  return (
    <div className="mb-1 flex min-w-0 items-center gap-1 text-sm">
      <Button
        variant="ghost"
        size="sm"
        className="h-7 shrink-0 px-1.5"
        aria-label={label}
        onClick={onBack}
      >
        <ChevronLeft className="size-4" aria-hidden="true" />
      </Button>
      <div className="flex min-w-0 flex-1 items-center gap-1 truncate font-medium">
        {children}
      </div>
    </div>
  )
}
