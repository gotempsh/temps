// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { ChevronRight } from 'lucide-react'
import * as React from 'react'
import { useSearchParams } from 'react-router'
import { AnalyticsDimensionIcon } from './AnalyticsDimensionIdentity'
import { usePanelViewAll } from './BreakdownCard-shared'
import { BreakdownList, DrillBack } from './BreakdownList'
import { rankBreakdown, useBreakdown, type OverviewRange } from './useBreakdown'
import { buildAnalyticsDimensionUrl } from './viewAllUrl'

type LocationLevel = 'country' | 'region' | 'city'

interface Drill {
  level: LocationLevel
  country?: string
  region?: string
}

const LEVEL_PLURAL: Record<LocationLevel, string> = {
  country: 'countries',
  region: 'regions',
  city: 'cities',
}

/** Visitors per country; a country opens its regions, a region its cities. */
export function LocationsPanel(range: OverviewRange) {
  const [searchParams] = useSearchParams()
  const [drill, setDrill] = React.useState<Drill>({ level: 'country' })
  const query = useBreakdown({
    ...range,
    groupBy: drill.level,
    filters: {
      ...(drill.country ? { filter_country: drill.country } : {}),
      ...(drill.region ? { filter_region: drill.region } : {}),
    },
  })
  const plural = LEVEL_PLURAL[drill.level]
  usePanelViewAll(
    drill.level === 'country'
      ? null
      : {
          href: buildAnalyticsDimensionUrl(
            range.project.slug,
            plural,
            searchParams
          ),
          label: `View all ${plural}`,
        }
  )

  const rows = React.useMemo(
    () =>
      rankBreakdown(query.data).map((item) => {
        const value = item.value || 'Unknown'
        return {
          key: value,
          label: value,
          icon: (
            <AnalyticsDimensionIcon dimension={drill.level} value={value} />
          ),
          count: item.count,
          percentage: item.percentage,
          onClick:
            drill.level !== 'city' && value !== 'Unknown'
              ? () =>
                  setDrill(
                    drill.level === 'country'
                      ? { level: 'region', country: value }
                      : {
                          level: 'city',
                          country: drill.country,
                          region: value,
                        }
                  )
              : undefined,
        }
      }),
    [query.data, drill]
  )

  const back = () =>
    setDrill(
      drill.level === 'city'
        ? { level: 'region', country: drill.country }
        : { level: 'country' }
    )

  return (
    <BreakdownList
      noun={plural}
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
      before={
        drill.level === 'country' ? undefined : (
          <DrillBack
            label={
              drill.level === 'city'
                ? `Back to ${drill.country}`
                : 'Back to all countries'
            }
            onBack={back}
          >
            <span className="truncate">{drill.country}</span>
            {drill.region && (
              <>
                <ChevronRight
                  className="size-3 shrink-0 text-muted-foreground"
                  aria-hidden="true"
                />
                <span className="truncate">{drill.region}</span>
              </>
            )}
          </DrillBack>
        )
      }
    />
  )
}
