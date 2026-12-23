// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  EventTimeline,
  OverviewSummaryResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import {
  type AskAiPrompt,
  useAskAiAlways,
} from '@/components/analytics/insights/ask-ai'
import type { AiInsightContext } from '@/components/analytics/insights/types'
import type { QuickFilter } from '@/hooks/useAnalyticsDateRange'
import { rangePhrase, type OverviewMetric } from '@/lib/overview-kpis'
import { useBreakdown, type OverviewRange } from './useBreakdown'

function projectRef(project: ProjectResponse) {
  return { id: project.id, slug: project.slug, name: project.name }
}

/**
 * What the AI is asked when the overview's numbers are not all loaded, or
 * the range has none: the same question, answered with its own tools.
 */
export function overviewFallbackPrompt({
  project,
  filter,
  startDate,
  endDate,
}: {
  project: ProjectResponse
  filter: QuickFilter
  startDate: Date | undefined
  endDate: Date | undefined
}): AskAiPrompt {
  const window =
    startDate && endDate
      ? ` (${startDate.toISOString()} to ${endDate.toISOString()})`
      : ''
  return {
    title: 'Analytics insights — web analytics overview',
    startPrompt: `Summarise how ${project.name}'s traffic and conversions are doing ${rangePhrase(filter)}${window}, compared with the period before. Use your analytics tools for the numbers, then name what stands out and one action worth taking.`,
  }
}

/** What the AI is asked from a project that has sent no analytics yet. */
export function analyticsSetupPrompt(project: ProjectResponse): AskAiPrompt {
  return {
    title: 'Set up web analytics',
    startPrompt: `${project.name} has not sent any analytics events yet. Help me add Temps web analytics to it: what to install for its framework, where it goes, and how to check that page views arrive.`,
  }
}

/**
 * What "Ask AI" starts from: the summary, the top channels and countries and
 * the chart's series by day. Nothing while nobody visited.
 */
function askAiContext({
  summary,
  hourly,
  channels,
  countries,
  metric,
  startDate,
  endDate,
}: {
  summary: OverviewSummaryResponse
  hourly: EventTimeline[]
  channels: { value: string; count: number }[]
  countries: { value: string; count: number }[]
  metric: OverviewMetric
  startDate: Date | undefined
  endDate: Date | undefined
}): AiInsightContext | undefined {
  if (summary.current.visitors === 0) return undefined
  // Only page views add up: summing hourly distinct visitors or sessions
  // would count one seen in two hours twice, so those send no daily series.
  const daily: Record<string, number> = {}
  for (const point of metric === 'page_views' ? hourly : []) {
    const day = point.date.slice(0, 10)
    daily[day] = (daily[day] ?? 0) + point.count
  }
  return {
    surface: 'web analytics overview',
    rangeStart: startDate?.toISOString(),
    rangeEnd: endDate?.toISOString(),
    stats: {
      current: summary.current,
      previous_period: summary.previous,
      returning_visitors: summary.returning_visitors,
      top_channels: channels.slice(0, 5),
      top_countries: countries.slice(0, 5),
      ...(metric === 'page_views' ? { daily_page_views: daily } : {}),
    },
  }
}

/**
 * The overview's "Ask AI", always available. Once every number of the range
 * has loaded (summary, chart, channels, countries) the chat starts from
 * them; before that, or with nobody in the range, from a question the model
 * answers with its tools. Never a mix of two windows under one label.
 */
export function useOverviewAskAi({
  project,
  startDate,
  endDate,
  environment,
  filter,
  summary,
  summaryPending,
  hourly,
  hourlyPending,
  metric,
}: OverviewRange & {
  filter: QuickFilter
  summary: OverviewSummaryResponse | undefined
  /** The summary still shows the previous window. */
  summaryPending: boolean
  hourly: EventTimeline[] | undefined
  hourlyPending: boolean
  metric: OverviewMetric
}): () => void {
  const range = { project, startDate, endDate, environment }
  // The same keys as the cards and "What changed": no extra requests.
  const channelsQuery = useBreakdown({ ...range, groupBy: 'channel' })
  const countriesQuery = useBreakdown({ ...range, groupBy: 'country' })
  const loaded =
    summary !== undefined &&
    !summaryPending &&
    hourly !== undefined &&
    !hourlyPending &&
    channelsQuery.isSuccess &&
    !channelsQuery.isPlaceholderData &&
    countriesQuery.isSuccess &&
    !countriesQuery.isPlaceholderData
  const context = loaded
    ? askAiContext({
        summary,
        hourly,
        channels: channelsQuery.data.items.map((item) => ({
          value: item.value || 'Direct',
          count: item.count,
        })),
        countries: countriesQuery.data.items.map((item) => ({
          value: item.value || 'Unknown',
          count: item.count,
        })),
        metric,
        startDate,
        endDate,
      })
    : undefined
  return useAskAiAlways(
    context,
    projectRef(project),
    overviewFallbackPrompt({ project, filter, startDate, endDate })
  )
}

/** "Ask AI" with no numbers to send: the range question, or setup help. */
export function useProjectAskAi(
  project: ProjectResponse,
  prompt: AskAiPrompt
): () => void {
  return useAskAiAlways(undefined, projectRef(project), prompt)
}
