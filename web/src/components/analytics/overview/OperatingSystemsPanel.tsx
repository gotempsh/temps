// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import * as React from 'react'
import { BreakdownList, DrillBack } from './BreakdownList'
import { OsIcon } from './TechnologyIcon'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'

/** Visitors per operating system; one opens its versions inside the panel. */
export function OperatingSystemsPanel(range: OverviewRange) {
  const [os, setOs] = React.useState<string | null>(null)
  const query = useBreakdown({
    ...range,
    groupBy: os ? 'operating_system_version' : 'operating_system',
    filters: os ? { filter_os: os } : undefined,
  })
  const rows = React.useMemo(
    () =>
      rankBreakdown(query.data).map((item) => {
        const value = item.value || 'Unknown'
        return {
          key: value,
          label: os ? `${os} ${value}` : value,
          icon: <OsIcon os={os ?? value} size={16} />,
          count: item.count,
          percentage: item.percentage,
          onClick: !os && value !== 'Unknown' ? () => setOs(value) : undefined,
        }
      }),
    [query.data, os]
  )
  return (
    <BreakdownList
      noun={os ? `${os} versions` : 'operating systems'}
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
      before={
        os ? (
          <DrillBack
            label="Back to all operating systems"
            onBack={() => setOs(null)}
          >
            {os} versions
          </DrillBack>
        ) : undefined
      }
    />
  )
}
