// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { fmtRatio } from '@/lib/insights-format'

/**
 * A variant's conversion rate as a dot, and its 95% interval as a whisker,
 * on a scale shared by every row of the table. Not a time series, so no
 * chart: one row, one line.
 */
export function RateInterval({
  rate,
  lower,
  upper,
  scale,
}: {
  rate: number | null | undefined
  lower: number | null | undefined
  upper: number | null | undefined
  /** The rate at the right edge. */
  scale: number
}) {
  if (rate === null || rate === undefined) return <span>—</span>
  const at = (value: number) =>
    `${Math.max(0, Math.min(1, value / scale)) * 100}%`
  const hasInterval =
    lower !== null &&
    lower !== undefined &&
    upper !== null &&
    upper !== undefined
  return (
    <div className="flex items-center gap-2">
      <span className="w-14 shrink-0 text-right tabular-nums">
        {fmtRatio(rate)}
      </span>
      <div
        className="relative hidden h-3 w-24 @xl:block"
        role="img"
        aria-label={
          hasInterval
            ? `${fmtRatio(rate)}, 95% interval ${fmtRatio(lower)} to ${fmtRatio(upper)}`
            : fmtRatio(rate)
        }
      >
        <div className="absolute inset-x-0 top-1/2 h-px bg-border" />
        {hasInterval ? (
          <div
            className="absolute top-1/2 h-0.5 -translate-y-1/2 bg-muted-foreground"
            style={{
              left: at(lower),
              width: `calc(${at(upper)} - ${at(lower)})`,
            }}
          />
        ) : null}
        <div
          className="absolute top-1/2 size-2 -translate-x-1/2 -translate-y-1/2 rounded-full bg-primary"
          style={{ left: at(rate) }}
        />
      </div>
    </div>
  )
}
