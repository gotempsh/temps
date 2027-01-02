// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageNamedByChromeContext, type PageWidth } from '@temps-sdk/ds'
import type { ReactNode } from 'react'
import { useLocation } from 'react-router'
import {
  AreaOffItems,
  type AreaOffEntry,
} from '@/components/console-areas/AreaOffItems'
import { PageContainer } from '@/components/layout/PageContainer'
import { useNavLabel, useText } from '@/i18n'
import {
  DropdownMenu,
  DropdownMenuContent,
} from '@/components/ui/dropdown-menu'
import { isAreaOn, type ConsoleAreas } from '@/lib/console-areas/areas'
import { useConsoleAreas } from '@/lib/console-areas/store'
import {
  SERVER_ENTITIES,
  SERVER_HOME,
  SERVER_PAGE,
  SERVER_VIEWS,
  isProjectsView,
  isServerPage,
  resolveServerLocation,
  type ServerNavArea,
  type ServerNavTab,
} from '@/lib/server-navigation'
import { AddTabTrigger, PageTabStrip, type PageTab } from './PageTabStrip'

/**
 * A page's views as one row of tabs; a view with several pages is a tab
 * that opens a menu of them.
 */
function viewTabs(
  views: readonly ServerNavArea[],
  area: ServerNavArea,
  tab: ServerNavTab | undefined
): PageTab[] {
  return views.map((view) => ({
    key: view.id,
    title: view.title,
    icon: view.icon,
    to: view.url,
    active: view.id === area.id,
    featureKey: view.featureKey,
    pages: view.tabs?.map((page) => ({
      key: page.url,
      title: page.title,
      icon: page.icon,
      to: page.url,
      active: view.id === area.id && page.url === tab?.url,
    })),
  }))
}

const tabsOf = (area: ServerNavArea, current: ServerNavTab): PageTab[] =>
  (area.tabs ?? []).map((item) => ({
    key: item.url,
    title: item.title,
    icon: item.icon,
    to: item.url,
    active: item.url === current.url,
    featureKey: item.featureKey,
  }))

/**
 * The views the reader's console lists, and the ones switched off. The view
 * shown is always listed: a page opened by its URL still has its tab.
 */
function splitViews(
  views: readonly ServerNavArea[],
  shown: ServerNavArea,
  areas: ConsoleAreas
): { listed: ServerNavArea[]; off: AreaOffEntry[] } {
  const isListed = (view: ServerNavArea) =>
    view.id === shown.id || isAreaOn(areas, view.id)
  return {
    listed: views.filter(isListed),
    off: views
      .filter((view) => !isListed(view))
      .map((view) => ({
        areaId: view.id,
        title: view.title,
        detail: view.description,
        icon: view.icon,
        to: view.url,
      })),
  }
}

/** The strip, then the page, which the selected tab names. */
function Chrome({
  width,
  label,
  tabs,
  off = [],
  children,
}: {
  width: PageWidth
  label: string
  tabs: PageTab[]
  /** The views switched off, offered under "Add" after the last tab. */
  off?: AreaOffEntry[]
  children: ReactNode
}) {
  return (
    <PageContainer width={width} innerClassName="space-y-0">
      <PageTabStrip
        label={label}
        tabs={tabs}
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
      />
      {/* The selected tab names the page; its title is not printed twice. */}
      <PageNamedByChromeContext.Provider value={true}>
        {children}
      </PageNamedByChromeContext.Provider>
    </PageContainer>
  )
}

/**
 * The tabs above a server-wide page.
 *
 * The Projects page carries what is seen across every project (logs,
 * errors, traces, analytics, alerts) as its one row of tabs. The Server
 * page carries every record of the server (nodes, databases, domains) the
 * same way. A view with several pages (Alerts, Databases and its backups)
 * is a tab that opens a menu of them. An area of Settings with several
 * pages has those as its tabs.
 *
 * A view the reader switched off (`lib/console-areas`) is not a tab; it is
 * under "Add" after the last one, which lists it again and opens it.
 *
 * Only a list page gets a strip: a record or a form below it (a database,
 * "Add domain") is one task and stands alone. The strip owns the gutters
 * here, so the page inside lines up with it and adds none of its own.
 */
export function ServerAreaChrome({ children }: { children: ReactNode }) {
  const { pathname } = useLocation()
  const { area, tab } = resolveServerLocation(pathname)
  const areas = useConsoleAreas()
  const t = useText('shell')
  const navLabel = useNavLabel()
  if (!area) return <>{children}</>
  const ownPage = pathname === area.url || tab !== undefined
  if (isProjectsView(area) && ownPage) {
    const views = splitViews([SERVER_HOME, ...SERVER_VIEWS], area, areas)
    return (
      <Chrome
        width={tab?.width ?? 'full'}
        label={t('views.of', { name: navLabel(SERVER_HOME.title) })}
        tabs={viewTabs(views.listed, area, tab)}
        off={views.off}
      >
        {children}
      </Chrome>
    )
  }
  if (isServerPage(area) && ownPage) {
    const views = splitViews(SERVER_ENTITIES, area, areas)
    return (
      <Chrome
        width={tab?.width ?? 'full'}
        label={t('views.of', { name: navLabel(SERVER_PAGE.title) })}
        tabs={viewTabs(views.listed, area, tab)}
        off={views.off}
      >
        {children}
      </Chrome>
    )
  }
  if (!area.tabs || !tab) return <>{children}</>
  return (
    <Chrome
      width={tab.width ?? 'full'}
      label={t('tabs.of', { name: navLabel(area.title) })}
      tabs={tabsOf(area, tab)}
    >
      {children}
    </Chrome>
  )
}
