// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Megaphone } from 'lucide-react'
import * as React from 'react'
import { useSearchParams } from 'react-router'
import { usePanelViewAll } from './BreakdownCard-shared'
import { BreakdownList } from './BreakdownList'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'
import { buildAnalyticsDimensionUrl } from './viewAllUrl'

type UtmField =
  'utm_source' | 'utm_medium' | 'utm_campaign' | 'utm_term' | 'utm_content'

const UTM_LABELS: Record<UtmField, string> = {
  utm_source: 'Source',
  utm_medium: 'Medium',
  utm_campaign: 'Campaign',
  utm_term: 'Term',
  utm_content: 'Content',
}

/** Visitors per UTM value of the field picked; untagged visits are left out. */
export function UtmPanel(range: OverviewRange) {
  const [searchParams] = useSearchParams()
  const [field, setField] = React.useState<UtmField>('utm_source')
  const query = useBreakdown({ ...range, groupBy: field })
  usePanelViewAll({
    href: buildAnalyticsDimensionUrl(range.project.slug, field, searchParams),
    label: `View all UTM ${UTM_LABELS[field].toLowerCase()} values`,
  })
  const rows = React.useMemo(
    () =>
      rankBreakdown(query.data)
        .filter((item) => item.value)
        .map((item) => ({
          key: item.value,
          label: item.value,
          icon: <Megaphone className="text-muted-foreground" />,
          count: item.count,
          percentage: item.percentage,
        })),
    [query.data]
  )
  return (
    <BreakdownList
      noun={`UTM ${UTM_LABELS[field].toLowerCase()} values`}
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
      emptyText={`No visits tagged with ${field} in this range.`}
      before={
        <div className="mb-1 px-1">
          <Select
            value={field}
            onValueChange={(value) => setField(value as UtmField)}
          >
            <SelectTrigger
              aria-label="UTM field"
              className="h-8 w-full text-sm sm:w-[160px]"
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {(Object.keys(UTM_LABELS) as UtmField[]).map((key) => (
                <SelectItem key={key} value={key}>
                  {UTM_LABELS[key]}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        </div>
      }
    />
  )
}
