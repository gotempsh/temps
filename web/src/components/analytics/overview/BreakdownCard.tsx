// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { LucideIcon } from 'lucide-react'
import * as React from 'react'
import { Link } from 'react-router'
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs'
import { cn } from '@/lib/utils'
import { ViewAllContext, type ViewAll } from './BreakdownCard-shared'

export type { ViewAll } from './BreakdownCard-shared'

export interface BreakdownTab {
  value: string
  label: string
  /** Leads the tab's label (DESIGN.md: every section tab has one). */
  icon: LucideIcon
  viewAll?: ViewAll
  /** What this tab's numbers count, when not the card's measure. */
  measure?: string
  content: React.ReactNode
}

/**
 * One overview card: a tab strip (or a title when it has one list), the
 * measure and "View all" on the right, then the visible tab's panel. Radix
 * unmounts the other panels, so only the visible tab queries.
 */
export function BreakdownCard({
  title,
  tabs,
  measure = 'Visitors',
  className,
}: {
  /** Names the card; shown as its heading when it has a single tab. */
  title: string
  tabs: BreakdownTab[]
  measure?: string
  className?: string
}) {
  const [active, setActive] = React.useState(tabs[0]?.value ?? '')
  const [override, setOverride] = React.useState<ViewAll | null>(null)
  const current = tabs.find((tab) => tab.value === active) ?? tabs[0]
  const viewAll = override ?? current?.viewAll

  return (
    <section
      aria-label={title}
      className={cn('min-w-0 rounded-lg border bg-card', className)}
    >
      <Tabs value={current?.value} onValueChange={setActive}>
        <div className="flex min-h-11 flex-wrap items-center justify-between gap-x-3 border-b px-4">
          {tabs.length > 1 ? (
            <TabsList
              aria-label={title}
              className="min-h-11 w-auto flex-wrap gap-x-4 gap-y-0 overflow-visible border-b-0"
            >
              {tabs.map((tab) => (
                <TabsTrigger
                  key={tab.value}
                  value={tab.value}
                  icon={tab.icon}
                  className="min-h-11 py-2"
                >
                  {tab.label}
                </TabsTrigger>
              ))}
            </TabsList>
          ) : (
            <h2 className="py-3 text-sm font-medium">{title}</h2>
          )}
          <div className="ml-auto flex shrink-0 items-center gap-3">
            <span className="text-xs text-muted-foreground">
              {current?.measure ?? measure}
            </span>
            {viewAll && (
              <Link
                to={viewAll.href}
                aria-label={viewAll.label}
                className="text-sm text-primary hover:text-primary/80 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring rounded-sm"
              >
                View all
              </Link>
            )}
          </div>
        </div>
        <ViewAllContext.Provider value={setOverride}>
          {tabs.length > 1 ? (
            tabs.map((tab) => (
              <TabsContent
                key={tab.value}
                value={tab.value}
                className="mt-0 p-3"
              >
                {tab.content}
              </TabsContent>
            ))
          ) : (
            // One list has no tab strip, so no tab panel either.
            <div className="p-3">{current?.content}</div>
          )}
        </ViewAllContext.Provider>
      </Tabs>
    </section>
  )
}
