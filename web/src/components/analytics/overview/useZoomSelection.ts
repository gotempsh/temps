// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ChartDateRange } from '@/lib/chart-range-selection'
import * as React from 'react'

/**
 * A window dragged on the chart, waiting to be applied. It belongs to the
 * range it was dragged on (`rangeKey`): once the range changes (a preset,
 * the date picker, Back), it is dropped, never applied to the new range.
 */
export function useZoomSelection(rangeKey: string) {
  const [selection, setSelection] = React.useState<{
    rangeKey: string
    range: ChartDateRange
  } | null>(null)
  // Dropped during render, React's pattern for state a prop invalidates:
  // returning to the old range later must not bring the selection back.
  if (selection && selection.rangeKey !== rangeKey) setSelection(null)
  const pending = selection?.rangeKey === rangeKey ? selection.range : null
  const setPending = React.useCallback(
    (range: ChartDateRange | null) =>
      setSelection(range ? { rangeKey, range } : null),
    [rangeKey]
  )
  return [pending, setPending] as const
}
