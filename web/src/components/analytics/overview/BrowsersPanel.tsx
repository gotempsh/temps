// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { BrowserLogo } from '@/components/ui/browser-logo'
import * as React from 'react'
import { BreakdownList, DrillBack } from './BreakdownList'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'

/** Visitors per browser; a browser opens its versions inside the panel. */
export function BrowsersPanel(range: OverviewRange) {
  const [browser, setBrowser] = React.useState<string | null>(null)
  const query = useBreakdown({
    ...range,
    groupBy: browser ? 'browser_version' : 'browser',
    filters: browser ? { filter_browser: browser } : undefined,
  })
  const rows = React.useMemo(
    () =>
      rankBreakdown(query.data).map((item) => {
        const value = item.value || 'Unknown'
        return {
          key: value,
          label: browser ? `${browser} ${value}` : value,
          icon: <BrowserLogo browser={browser ?? value} size={16} />,
          count: item.count,
          percentage: item.percentage,
          onClick:
            !browser && value !== 'Unknown'
              ? () => setBrowser(value)
              : undefined,
        }
      }),
    [query.data, browser]
  )
  return (
    <BreakdownList
      noun={browser ? `${browser} versions` : 'browsers'}
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
      before={
        browser ? (
          <DrillBack
            label="Back to all browsers"
            onBack={() => setBrowser(null)}
          >
            {browser} versions
          </DrillBack>
        ) : undefined
      }
    />
  )
}
