// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { MetricSummary } from '@/components/data-display/MetricSummary'

export function AnalyticsSummary({
  loading,
  visitors,
  sessions,
  pages,
  returningPercentage,
}: {
  loading?: boolean
  visitors: number
  sessions: number
  pages: number
  returningPercentage?: number
}) {
  return (
    <MetricSummary
      loading={loading}
      metrics={[
        {
          label: 'Visitors',
          value: visitors,
          hint:
            returningPercentage == null
              ? undefined
              : `${returningPercentage}% returning`,
        },
        { label: 'Sessions', value: sessions },
        { label: 'Pages', value: pages },
      ]}
    />
  )
}
