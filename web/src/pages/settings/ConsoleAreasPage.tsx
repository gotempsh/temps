// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader } from '@temps-sdk/ds'
import { useEffect, useId } from 'react'
import { ConsoleStartChoice } from '@/components/console-areas/ConsoleStartChoice'
import { FeatureMaturityBadge } from '@/components/feature-maturity/FeatureMaturityBadge'
import { Switch } from '@/components/ui/switch'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import {
  CORE_AREA_TITLES,
  EVERYTHING,
  OPTIONAL_AREA_GROUPS,
  SIMPLE,
  isAreaOn,
  presetOf,
  type ConsoleAreas,
  type ConsoleBase,
} from '@/lib/console-areas/areas'
import {
  setAreaOn,
  useConsoleAreas,
  writeConsoleAreas,
} from '@/lib/console-areas/store'
import type { ServerNavArea } from '@/lib/server-navigation'

const PRESETS: Record<ConsoleBase, ConsoleAreas> = {
  simple: SIMPLE,
  everything: EVERYTHING,
}

function AreaRow({ area, on }: { area: ServerNavArea; on: boolean }) {
  const id = useId()
  return (
    <li className="flex min-w-0 items-start gap-3 px-4 py-3">
      <span className="mt-0.5 grid size-8 shrink-0 place-items-center rounded-lg border bg-muted/40 text-muted-foreground [&>svg]:size-4">
        <area.icon />
      </span>
      <div className="min-w-0 flex-1">
        <div className="flex flex-wrap items-center gap-2">
          <label htmlFor={id} className="text-sm font-medium">
            {area.title}
          </label>
          <FeatureMaturityBadge featureKey={area.featureKey} compact />
        </div>
        <p className="mt-0.5 text-xs text-muted-foreground">
          {area.description}
        </p>
      </div>
      <Switch
        id={id}
        data-area={area.id}
        checked={on}
        onCheckedChange={(checked) => setAreaOn(area.id, checked)}
      />
    </li>
  )
}

/**
 * Which areas the menus list: the two starting points, then one switch per
 * optional area. It changes this browser's menus and nothing on the server,
 * so every change applies at once and there is nothing to save.
 */
export function ConsoleAreasPage() {
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Console' },
    ])
  }, [setBreadcrumbs])
  usePageTitle('Console')
  const areas = useConsoleAreas()
  const preset = presetOf(areas)
  return (
    <>
      <PageHeader
        title="Console"
        description="Applies to this browser. An area that is off still opens from search."
      />
      <ConsoleStartChoice
        value={preset === 'custom' ? null : preset}
        onChange={(base) => writeConsoleAreas(PRESETS[base])}
      />
      {OPTIONAL_AREA_GROUPS.map((group) => (
        <section
          key={group.label}
          aria-labelledby={`console-areas-${group.label}`}
          className="space-y-3"
        >
          <h2
            id={`console-areas-${group.label}`}
            className="text-sm font-medium text-muted-foreground"
          >
            {group.label}
          </h2>
          <ul className="divide-y rounded-xl border bg-card">
            {group.areas.map((area) => (
              <AreaRow
                key={area.id}
                area={area}
                on={isAreaOn(areas, area.id)}
              />
            ))}
          </ul>
        </section>
      ))}
      <p className="text-xs text-muted-foreground">
        Always listed: {CORE_AREA_TITLES.join(', ')}.
      </p>
    </>
  )
}
