// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getPropertyBreakdownOptions } from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { useWindowQuery } from '@/hooks/useWindowQuery'
import { ExternalLink, ShieldOff } from 'lucide-react'
import * as React from 'react'
import {
  ExcludeTrafficDialog,
  type ExcludeTrafficTarget,
} from '../ExcludeTrafficDialog'
import { BreakdownList, DrillBack } from './BreakdownList'
import { getReferrerDisplayName, ReferrerIcon } from './ReferrerIdentity'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'

/**
 * Visitors per referring site. A referrer opens its detail in the panel:
 * the site, the pages its visitors landed on, and "Exclude from analytics".
 */
export function ReferrersPanel(range: OverviewRange) {
  const [selected, setSelected] = React.useState<string | null>(null)
  const [excludeTarget, setExcludeTarget] =
    React.useState<ExcludeTrafficTarget | null>(null)
  const query = useBreakdown({ ...range, groupBy: 'referrer_hostname' })
  const ranked = React.useMemo(() => rankBreakdown(query.data), [query.data])

  const rows = ranked.map((item) => {
    const hostname = item.value || 'Direct'
    return {
      key: hostname,
      label: getReferrerDisplayName(hostname),
      icon: <ReferrerIcon domain={hostname} />,
      count: item.count,
      percentage: item.percentage,
      onClick: () => setSelected(hostname),
    }
  })

  return (
    <>
      {selected ? (
        <ReferrerDetail
          {...range}
          hostname={selected}
          share={ranked.find((r) => (r.value || 'Direct') === selected)}
          onBack={() => setSelected(null)}
          onExclude={() =>
            setExcludeTarget({ kind: 'referrer', value: selected })
          }
        />
      ) : (
        <BreakdownList
          noun="referrers"
          isLoading={query.isLoading}
          isError={query.isError}
          onRetry={() => void query.refetch()}
          rows={rows}
        />
      )}
      <ExcludeTrafficDialog
        projectId={range.project.id}
        projectSlug={range.project.slug}
        target={excludeTarget}
        onClose={() => setExcludeTarget(null)}
      />
    </>
  )
}

function ReferrerDetail({
  project,
  startDate,
  endDate,
  environment,
  hostname,
  share,
  onBack,
  onExclude,
}: OverviewRange & {
  hostname: string
  share?: { count: number; percentage: number }
  onBack: () => void
  onExclude: () => void
}) {
  const pages = useWindowQuery({
    ...getPropertyBreakdownOptions({
      path: { project_id: project.id },
      query: {
        start_date: startDate ? startDate.toISOString() : '',
        end_date: endDate ? endDate.toISOString() : '',
        group_by: 'pathname',
        environment_id: environment,
        aggregation_level: 'visitors',
        filter_referrer: hostname,
        limit: 5,
      },
    }),
    enabled: !!startDate && !!endDate,
  })
  const pageRows = rankBreakdown(pages.data).map((item) => ({
    key: item.value || '/',
    label: item.value || '/',
    icon: null,
    count: item.count,
    percentage: item.percentage,
  }))
  return (
    <div className="min-w-0 space-y-2">
      <DrillBack label="Back to all referrers" onBack={onBack}>
        <ReferrerIcon domain={hostname} />
        <span className="truncate">{getReferrerDisplayName(hostname)}</span>
        {share && (
          <span className="shrink-0 font-normal text-muted-foreground tabular-nums">
            {share.count.toLocaleString()} · {share.percentage.toFixed(1)}%
          </span>
        )}
      </DrillBack>
      {hostname !== 'Direct' && (
        <div className="flex flex-wrap items-center gap-2 px-1">
          <Button variant="outline" size="sm" className="h-7 text-xs" asChild>
            <a
              href={`https://${hostname}`}
              target="_blank"
              rel="noopener noreferrer"
            >
              <ExternalLink className="size-3" aria-hidden="true" />
              Visit site
            </a>
          </Button>
          <Button
            variant="outline"
            size="sm"
            className="h-7 text-xs"
            onClick={onExclude}
          >
            <ShieldOff className="size-3" aria-hidden="true" />
            Exclude from analytics
          </Button>
        </div>
      )}
      <BreakdownList
        noun={`pages from ${getReferrerDisplayName(hostname)}`}
        label="Pages its visitors landed on"
        isLoading={pages.isLoading}
        isError={pages.isError}
        onRetry={() => void pages.refetch()}
        rows={pageRows}
      />
    </div>
  )
}
