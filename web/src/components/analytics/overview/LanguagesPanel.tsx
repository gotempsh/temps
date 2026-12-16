// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getLanguageName } from '@/lib/analytics-language'
import { Languages } from 'lucide-react'
import * as React from 'react'
import { BreakdownList } from './BreakdownList'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'

/** Visitors per browser language, named, with the tag beside the name. */
export function LanguagesPanel(range: OverviewRange) {
  const query = useBreakdown({ ...range, groupBy: 'language' })
  const rows = React.useMemo(
    () =>
      rankBreakdown(query.data).map((item) => {
        const code = item.value || 'Unknown'
        const name = getLanguageName(item.value || '')
        return {
          key: code,
          label: name,
          icon: <Languages className="text-muted-foreground" />,
          count: item.count,
          percentage: item.percentage,
          subtitle: code !== name ? code : undefined,
        }
      }),
    [query.data]
  )
  return (
    <BreakdownList
      noun="languages"
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
    />
  )
}
