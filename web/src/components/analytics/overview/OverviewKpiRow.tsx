// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@/components/ui/button'
import { Skeleton } from '@/components/ui/skeleton'
import type { FormattedChange, OverviewMetric } from '@/lib/overview-kpis'
import { cn } from '@/lib/utils'
import { ArrowDown, ArrowUp, Minus } from 'lucide-react'
import * as React from 'react'
import { Link } from 'react-router'
import type { KpiTile } from './useOverviewKpis'

const TONE: Record<FormattedChange['tone'], string> = {
  good: 'text-success-strong',
  bad: 'text-destructive',
  neutral: 'text-muted-foreground',
}

/** "▲ 12%" with the arrow, sign and colour; the words are for screen readers. */
export function ChangeBadge({ change }: { change: FormattedChange }) {
  const Arrow =
    change.direction === 'up'
      ? ArrowUp
      : change.direction === 'down'
        ? ArrowDown
        : change.direction === 'flat'
          ? Minus
          : null
  return (
    <span
      className={cn(
        'inline-flex items-center gap-0.5 text-xs font-medium tabular-nums',
        TONE[change.tone]
      )}
      title={change.description}
    >
      {Arrow && <Arrow className="size-3" aria-hidden="true" />}
      <span aria-hidden="true">{change.text}</span>
      <span className="sr-only">{change.description}</span>
    </span>
  )
}

function TileBody({
  tile,
  loading,
  ids,
}: {
  tile: KpiTile
  loading: boolean
  /** For a tab: its label names it, its value and change describe it. */
  ids?: { label: string; value: string }
}) {
  return (
    <>
      <span
        id={ids?.label}
        className="block text-xs text-muted-foreground sm:text-sm"
      >
        {tile.label}
      </span>
      <span
        id={ids?.value}
        className="mt-1 flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5"
      >
        {loading ? (
          <Skeleton className="h-7 w-14" />
        ) : (
          <span
            className="text-xl font-semibold tabular-nums sm:text-2xl"
            title={tile.exact}
          >
            <span className="sm:hidden" aria-hidden="true">
              {tile.compact}
            </span>
            <span className="sr-only sm:not-sr-only">{tile.display}</span>
          </span>
        )}
        {!loading && tile.change && <ChangeBadge change={tile.change} />}
      </span>
      {!loading && (tile.hint || tile.link) && (
        <span className="mt-1 flex min-w-0 items-baseline gap-1 text-xs text-muted-foreground">
          {tile.hint && (
            <span className="truncate" title={tile.hint}>
              {tile.hint}
            </span>
          )}
          {tile.hint && tile.link && <span aria-hidden="true">·</span>}
          {tile.link && (
            <Link
              to={tile.link.href}
              aria-label={tile.link.label}
              className="shrink-0 text-primary hover:text-primary/80"
            >
              {tile.link.text}
            </Link>
          )}
        </span>
      )}
    </>
  )
}

/**
 * The overview's KPI tiles. Visitors, Sessions and Page views are tabs that
 * pick the chart's series; the others are plain values with a link.
 */
export function OverviewKpiRow({
  tiles,
  selected,
  onSelect,
  onPreview,
  loading = false,
  error = false,
  onRetry,
  chartId,
}: {
  tiles: KpiTile[]
  selected: OverviewMetric
  onSelect: (metric: OverviewMetric) => void
  /** A tab is pointed at or focused: a chance to fetch its series early. */
  onPreview?: (metric: OverviewMetric) => void
  loading?: boolean
  error?: boolean
  onRetry?: () => void
  /** The id of the chart the tabs drive, when it is on the page. */
  chartId?: string
}) {
  const tabs = tiles.filter((tile) => tile.metric)
  const values = tiles.filter((tile) => !tile.metric)
  const refs = React.useRef<Record<string, HTMLButtonElement | null>>({})

  const onKeyDown = (event: React.KeyboardEvent) => {
    const index = tabs.findIndex((tile) => tile.metric === selected)
    const last = tabs.length - 1
    const next =
      event.key === 'ArrowRight'
        ? index === last
          ? 0
          : index + 1
        : event.key === 'ArrowLeft'
          ? index === 0
            ? last
            : index - 1
          : event.key === 'Home'
            ? 0
            : event.key === 'End'
              ? last
              : null
    if (next === null) return
    event.preventDefault()
    const metric = tabs[next].metric
    if (!metric) return
    onSelect(metric)
    refs.current[metric]?.focus()
  }

  const cell =
    'flex min-w-0 flex-col justify-start bg-card p-3 text-left @lg:p-4'
  const odd = tiles.length % 2 === 1

  return (
    <div className="@container">
      <div
        className={cn(
          'grid grid-cols-2 gap-px bg-border',
          tiles.length > 5 ? '@4xl:grid-cols-6' : '@4xl:grid-cols-5'
        )}
        aria-busy={loading}
      >
        <div
          role="tablist"
          aria-label="Chart metric"
          className="contents"
          onKeyDown={onKeyDown}
        >
          {tabs.map((tile) => {
            const metric = tile.metric as OverviewMetric
            const isSelected = metric === selected
            return (
              <button
                key={tile.id}
                ref={(node) => {
                  refs.current[metric] = node
                }}
                type="button"
                role="tab"
                id={`overview-tab-${metric}`}
                aria-labelledby={`overview-tab-${metric}-label`}
                aria-describedby={`overview-tab-${metric}-value`}
                aria-selected={isSelected}
                aria-controls={chartId}
                tabIndex={isSelected ? 0 : -1}
                onClick={() => onSelect(metric)}
                onPointerEnter={() => onPreview?.(metric)}
                onFocus={() => onPreview?.(metric)}
                className={cn(
                  cell,
                  'transition-colors hover:bg-muted/30 focus-visible:relative focus-visible:z-10 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
                  isSelected &&
                    'bg-muted/40 shadow-[inset_0_-2px_0_var(--primary)] hover:bg-muted/40'
                )}
              >
                <TileBody
                  tile={tile}
                  loading={loading}
                  ids={{
                    label: `overview-tab-${metric}-label`,
                    value: `overview-tab-${metric}-value`,
                  }}
                />
              </button>
            )
          })}
        </div>
        {values.map((tile, index) => (
          <div
            key={tile.id}
            className={cn(
              cell,
              odd && index === values.length - 1 && 'col-span-2 @4xl:col-span-1'
            )}
          >
            <TileBody tile={tile} loading={loading} />
          </div>
        ))}
        {error && (
          <div
            role="alert"
            className="col-span-full flex items-center justify-between gap-3 bg-card px-4 py-2 text-sm text-muted-foreground"
          >
            <span>Couldn&apos;t load the numbers for this range.</span>
            <Button variant="outline" size="sm" onClick={onRetry}>
              Retry
            </Button>
          </div>
        )}
      </div>
    </div>
  )
}
