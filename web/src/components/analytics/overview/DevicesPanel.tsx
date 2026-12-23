// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import * as React from 'react'
import { BreakdownList } from './BreakdownList'
import { DeviceIcon } from './TechnologyIcon'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'

/** Visitors per device type: desktop, mobile, tablet. */
export function DevicesPanel(range: OverviewRange) {
  const query = useBreakdown({ ...range, groupBy: 'device_type' })
  const rows = React.useMemo(
    () =>
      rankBreakdown(query.data).map((item) => {
        const device = item.value || 'Unknown'
        return {
          key: device,
          label: device,
          icon: <DeviceIcon device={device} />,
          count: item.count,
          percentage: item.percentage,
        }
      }),
    [query.data]
  )
  return (
    <BreakdownList
      noun="devices"
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
    />
  )
}
