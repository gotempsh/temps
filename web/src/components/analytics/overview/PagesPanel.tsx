// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { FileText } from 'lucide-react'
import * as React from 'react'
import { useSearchParams } from 'react-router'
import { BreakdownList } from './BreakdownList'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'
import { buildAnalyticsPagesUrl } from './viewAllUrl'

/** Top pages by visitors; each row opens the page in the Pages report. */
export function PagesPanel(range: OverviewRange) {
  const [searchParams] = useSearchParams()
  const query = useBreakdown({ ...range, groupBy: 'pathname' })
  const rows = React.useMemo(
    () =>
      rankBreakdown(query.data).map((item) => {
        const page = item.value || '/'
        return {
          key: page,
          label: page,
          icon: <FileText className="text-muted-foreground" />,
          count: item.count,
          percentage: item.percentage,
          href: buildAnalyticsPagesUrl(range.project.slug, searchParams, page),
        }
      }),
    [query.data, range.project.slug, searchParams]
  )
  return (
    <BreakdownList
      noun="pages"
      label="Top pages by visitors"
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
    />
  )
}
