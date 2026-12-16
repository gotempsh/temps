// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Button } from '@/components/ui/button'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { Sparkles } from 'lucide-react'
import type { AiInsightContext, Insight, InsightTone } from './types'
import { useAskAi, type InsightsProject } from './ask-ai'

export type { InsightsProject } from './ask-ai'

interface InsightsPanelProps {
  /** Stat insights derived from the page's data (see `derive.ts`). */
  insights: Insight[]
  isLoading?: boolean
  /**
   * When set (together with `project`), the panel offers an "Ask AI" action
   * that opens the project's AI chat seeded with these stats. Omit to render
   * a stats-only panel.
   */
  aiContext?: AiInsightContext
  /**
   * The page still shows the previous window's data while a moved one loads:
   * "Ask AI" stays on screen, disabled, until the stats match the window.
   */
  aiPending?: boolean
  project?: InsightsProject
  emptyText?: string
}

const TONE_DOT: Record<InsightTone, string> = {
  positive: 'bg-success',
  negative: 'bg-destructive',
  neutral: 'bg-muted-foreground/40',
}

function InsightRow({ insight }: { insight: Insight }) {
  return (
    <li className="flex items-start justify-between gap-4 px-4 py-2.5">
      <div className="flex min-w-0 items-start gap-2.5">
        <span
          className={`mt-1.5 size-1.5 shrink-0 rounded-full ${TONE_DOT[insight.tone]}`}
          aria-hidden="true"
        />
        <div className="min-w-0">
          <p className="text-sm font-medium break-words">{insight.title}</p>
          {insight.detail && (
            <p className="text-sm text-muted-foreground break-words">
              {insight.detail}
            </p>
          )}
        </div>
      </div>
      {insight.value && (
        <span className="shrink-0 text-sm font-semibold tabular-nums">
          {insight.value}
        </span>
      )}
    </li>
  )
}

function RowSkeleton() {
  return (
    <li className="flex items-start justify-between gap-4 px-4 py-2.5">
      <div className="flex min-w-0 flex-1 items-start gap-2.5">
        <Skeleton className="mt-1.5 size-1.5 shrink-0 rounded-full" />
        <div className="min-w-0 flex-1 space-y-2">
          <Skeleton className="h-4 w-3/5" />
          <Skeleton className="h-3.5 w-4/5" />
        </div>
      </div>
      <Skeleton className="h-4 w-10 shrink-0" />
    </li>
  )
}

/**
 * Shared insights surface for analytics pages. Renders stat insights the
 * page derived from data it already has. The "Ask AI" action opens the
 * project's AI chat (assistant dock) seeded with the same stats — read-only
 * chat is available by default; write actions stay behind the project's
 * manual opt-in and per-action confirmation.
 */
export function InsightsPanel({
  insights,
  isLoading,
  aiContext,
  aiPending = false,
  project,
  emptyText = 'Not enough data in this period to surface insights.',
}: InsightsPanelProps) {
  const askAi = useAskAi(aiContext, project)

  return (
    <Card>
      <CardHeader className="py-3">
        <div className="flex items-center justify-between gap-2">
          <CardTitle className="text-sm font-medium">Insights</CardTitle>
          {(askAi || (aiPending && project)) && (
            <Button
              variant="outline"
              size="sm"
              className="h-7 shrink-0 gap-1.5"
              disabled={isLoading || !askAi}
              onClick={askAi}
            >
              <Sparkles className="size-4 shrink-0" />
              <span className="max-sm:sr-only">Ask AI</span>
            </Button>
          )}
        </div>
      </CardHeader>
      <CardContent className="p-0">
        {isLoading ? (
          <ul role="list" className="divide-y">
            <RowSkeleton />
            <RowSkeleton />
            <RowSkeleton />
          </ul>
        ) : insights.length === 0 ? (
          <p className="px-4 pb-4 text-sm text-muted-foreground">{emptyText}</p>
        ) : (
          <ul role="list" className="divide-y">
            {insights.map((insight) => (
              <InsightRow key={insight.id} insight={insight} />
            ))}
          </ul>
        )}
      </CardContent>
    </Card>
  )
}
