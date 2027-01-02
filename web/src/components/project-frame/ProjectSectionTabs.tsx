// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Rocket } from 'lucide-react'
import { useLocation, useSearchParams } from 'react-router'
import {
  AreaOffItems,
  type AreaOffEntry,
} from '@/components/console-areas/AreaOffItems'
import {
  AddTabTrigger,
  PageTabStrip,
} from '@/components/navigation/PageTabStrip'
import { useNavLabel, useText } from '@/i18n'
import { ViewMenuButton } from '@/components/navigation/ViewMenuButton'
import {
  DropdownMenu,
  DropdownMenuContent,
} from '@/components/ui/dropdown-menu'
import { SERVICE_SECTION_AREA, isAreaOn } from '@/lib/console-areas/areas'
import { useConsoleAreas } from '@/lib/console-areas/store'
import { ENVIRONMENT_PARAM } from '@/lib/project-environment-selection'
import {
  heldSectionOf,
  projectEntityViewOf,
  projectRoot,
  tabHoldsLocation,
  type ProjectNavLocation,
  type ProjectNavTab,
} from '@/lib/project-navigation'

/**
 * The pages of the view shown, as the one row of tabs of a service's page.
 * The views themselves (Overview, Deployments, Logs, Errors, Settings) are
 * listed under the service in the sidebar; on a phone a button names the
 * one shown and opens that list. A page that holds several (Errors'
 * settings, the Overview's metrics) is a tab that opens a menu, never a
 * second row.
 *
 * The tabs navigate between URLs, so they are links (new tab, copy link and
 * history work), and each keeps the selected environment.
 */
export function ProjectSectionTabs({
  project,
  location,
}: {
  project: { slug: string; source_type?: string | null }
  location: ProjectNavLocation
}) {
  const t = useText('shell')
  const navLabel = useNavLabel()
  const [searchParams] = useSearchParams()
  const { pathname } = useLocation()
  const shownUrl = (location.view ?? location.tab).url
  const env = searchParams.get(ENVIRONMENT_PARAM)
  const query = env ? `?${ENVIRONMENT_PARAM}=${encodeURIComponent(env)}` : ''
  const root = projectRoot(project.slug)
  const to = (url: string) => `${root}/${url}${query}`
  // "Add hosting" belongs to no view.
  const onHosting =
    pathname === `${root}/hosting` || pathname.startsWith(`${root}/hosting/`)
  const shown = onHosting ? undefined : projectEntityViewOf(project, location)
  const areas = useConsoleAreas()
  // A section this view holds whose area the reader switched off (Traces
  // in Logs) is not a tab unless it is the page shown; "Add" lists it.
  const areaOff = (item: ProjectNavTab) => {
    const held = shown && heldSectionOf(shown, item)
    const area = held && SERVICE_SECTION_AREA[held]
    return area && !isAreaOn(areas, area) && !tabHoldsLocation(item, location)
      ? area
      : undefined
  }
  const off: AreaOffEntry[] = (shown?.tabs ?? []).flatMap((item) => {
    const areaId = areaOff(item)
    return areaId
      ? [{ areaId, title: item.title, icon: item.icon, to: to(item.url) }]
      : []
  })
  return (
    <>
      <ViewMenuButton
        title={navLabel(shown?.title ?? 'Add hosting')}
        icon={shown?.icon ?? Rocket}
      />
      {shown && (
        <PageTabStrip
          label={t('tabs.of', { name: navLabel(shown.title) })}
          trailing={
            off.length > 0 && (
              <DropdownMenu>
                <AddTabTrigger />
                <DropdownMenuContent align="start" className="w-72">
                  <AreaOffItems entries={off} />
                </DropdownMenuContent>
              </DropdownMenu>
            )
          }
          tabs={shown.tabs
            .filter((item) => !areaOff(item))
            .map((item) => ({
              key: item.url,
              title: item.title,
              icon: item.icon,
              to: to(item.url),
              active: tabHoldsLocation(item, location),
              // A section held by this view (Traces in Logs) is where the
              // quick tour points for it.
              tour: heldSectionOf(shown, item),
              pages: item.views?.map((page) => ({
                key: page.url,
                title: page.title,
                icon: page.icon,
                to: to(page.url),
                active: page.url === shownUrl,
              })),
            }))}
        />
      )}
    </>
  )
}
