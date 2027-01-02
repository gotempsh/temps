// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Globe, Plus } from 'lucide-react'
import { useEffect, useRef } from 'react'
import { Link, useLocation, useSearchParams } from 'react-router'
import {
  getProjectBySlugOptions,
  getProjectsMonitorHealthOptions,
  listCustomDomainsForProjectOptions,
} from '@/api/client/@tanstack/react-query.gen'
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuTrigger,
} from '@/components/ui/dropdown-menu'
import {
  SidebarMenu,
  SidebarMenuButton,
  SidebarMenuItem,
  SidebarMenuSubButton,
  SidebarMenuSubItem,
  SidebarSeparator,
} from '@/components/ui/sidebar'
import { domainState, domainsRowState } from '@/lib/entity-tree'
import { ENVIRONMENT_PARAM } from '@/lib/project-environment-selection'
import { projectRoot } from '@/lib/project-navigation'
import { scrollElementIntoView } from '@/lib/scroll-to-element'
import { useNavLabel, useText } from '@/i18n'
import { cn } from '@/lib/utils'
import { UnusedViewItems, type EntityView } from './EntityViewTabs'
import { RowState } from './RowState'
import { useServiceViews, type ServiceRef } from './use-service-views'

const ACTIVE = 'bg-sidebar-accent text-sidebar-accent-foreground'

/** `page` on the view's own page, `true` on a page below it. */
function currentOf(view: EntityView, pathname: string) {
  if (!view.active) return undefined
  return view.to.split('?')[0] === pathname ? 'page' : 'true'
}

/**
 * The views of the service shown, as the rows under it in the tree:
 * Deployments, Logs, Errors, the data it has, then Settings. This is where
 * a service's views are chosen, on a phone as on a desktop; its page keeps
 * one row of tabs for the pages of the view shown.
 */
export function ServiceViewRows({
  service,
  onNavigate,
}: {
  service: ServiceRef
  onNavigate: () => void
}) {
  const t = useText('shell')
  const navLabel = useNavLabel()
  const { pathname } = useLocation()
  const { listed, unused } = useServiceViews(service)
  const domains = useQuery({
    ...listCustomDomainsForProjectOptions({
      path: { project_id: service.id ?? 0 },
    }),
    staleTime: 60_000,
    retry: false,
    enabled: service.id !== undefined && service.source_type !== 'external',
  })
  const domainList = domains.data?.domains ?? []
  // Whether visitors can get to it, for the environment the tree's own
  // state is about (production). Read from what reachability last judged;
  // it never resolves a name for this row.
  const servedHere =
    service.id !== undefined && service.source_type !== 'external'
  const health = useQuery({
    ...getProjectsMonitorHealthOptions({
      query: { project_ids: String(service.id ?? 0) },
    }),
    staleTime: 60_000,
    refetchInterval: 60_000,
    retry: false,
    enabled: servedHere,
  })
  const reach = health.data?.projects?.[String(service.id ?? 0)]?.reachable
  const domainsUrl = `${projectRoot(service.slug)}/domains`
  // Like every view's link, it keeps the environment chosen in the bar.
  const [searchParams] = useSearchParams()
  const env = searchParams.get(ENVIRONMENT_PARAM)
  const environmentQuery = env
    ? `?${ENVIRONMENT_PARAM}=${encodeURIComponent(env)}`
    : ''
  // With its own row, the Domains page is marked there, not on the
  // Overview that holds it as a tab.
  const onDomains = servedHere && pathname === domainsUrl
  const shown = onDomains ? 'domains' : listed.find((view) => view.active)?.key
  const list = useRef<HTMLLIElement>(null)
  // In a long tree, or a drawer just opened, the view shown may be below
  // the fold: the menu opens on where the user is.
  useEffect(() => {
    const row = list.current?.parentElement?.querySelector<HTMLElement>(
      '[data-view][aria-current]'
    )
    if (row) scrollElementIntoView(row, { block: 'nearest' })
  }, [shown])
  return (
    <>
      {listed.map((item, index) => {
        const view = onDomains ? { ...item, active: false } : item
        return (
          <SidebarMenuSubItem
            key={view.key}
            ref={index === 0 ? list : undefined}
          >
            <SidebarMenuSubButton asChild isActive={view.active}>
              <Link
                to={view.to}
                data-view={view.key}
                data-tour={view.tour}
                aria-current={currentOf(view, pathname)}
                onClick={onNavigate}
                className={cn(view.active && ACTIVE)}
              >
                <view.icon aria-hidden="true" />
                <span>{view.title}</span>
              </Link>
            </SidebarMenuSubButton>
          </SidebarMenuSubItem>
        )
      })}
      {unused.length > 0 && (
        <SidebarMenuSubItem>
          <DropdownMenu>
            <DropdownMenuTrigger asChild>
              <SidebarMenuSubButton
                asChild
                className="w-full text-muted-foreground"
              >
                <button type="button" aria-label={t('views.add')}>
                  <Plus aria-hidden="true" />
                  <span>{t('add')}</span>
                </button>
              </SidebarMenuSubButton>
            </DropdownMenuTrigger>
            <DropdownMenuContent side="bottom" align="start" className="w-72">
              <UnusedViewItems views={unused} onNavigate={onNavigate} />
            </DropdownMenuContent>
          </DropdownMenu>
        </SidebarMenuSubItem>
      )}
      {/* Where visitors get to it: always one row, whatever the number of
          addresses, so each hostname is read in full on their page. It is
          there before any domain is added, saying the app only opens on
          this computer: what is not set up is shown, not hidden. A domain
          in trouble that the route does not account for (a certificate
          whose renewal failed, a redirect domain not pointed yet) is still
          counted on the row. */}
      {servedHere && (
        <SidebarMenuSubItem>
          <SidebarMenuSubButton asChild isActive={onDomains}>
            <Link
              to={`${domainsUrl}${environmentQuery}`}
              data-view="domains"
              aria-current={onDomains ? 'page' : undefined}
              onClick={onNavigate}
              // Its name and state are never cut: when both do not fit,
              // the state goes under the name, in the tree's column of
              // states.
              className={cn(
                'h-auto min-h-7 flex-wrap gap-y-0.5 py-1',
                onDomains && ACTIVE
              )}
            >
              <Globe aria-hidden="true" />
              <span className="shrink-0">{navLabel('Domains')}</span>
              <RowState
                state={domainsRowState(
                  reach,
                  domainList.map((domain) => domainState(domain.status))
                )}
              />
            </Link>
          </SidebarMenuSubButton>
        </SidebarMenuSubItem>
      )}
    </>
  )
}

function CompactViews({ service }: { service: ServiceRef }) {
  const t = useText('shell')
  const { pathname } = useLocation()
  const { listed, unused } = useServiceViews(service)
  return (
    <>
      <SidebarSeparator />
      <SidebarMenu aria-label={t('views.of', { name: service.slug })}>
        {listed.map((view) => (
          <SidebarMenuItem key={view.key}>
            <SidebarMenuButton
              asChild
              tooltip={view.title}
              className={cn('justify-center', view.active && ACTIVE)}
            >
              <Link
                to={view.to}
                data-view={view.key}
                data-tour={view.tour}
                aria-label={view.title}
                aria-current={currentOf(view, pathname)}
              >
                <view.icon aria-hidden="true" />
              </Link>
            </SidebarMenuButton>
          </SidebarMenuItem>
        ))}
        {unused.length > 0 && (
          <SidebarMenuItem>
            <DropdownMenu>
              <DropdownMenuTrigger asChild>
                <SidebarMenuButton
                  tooltip={t('add')}
                  aria-label={t('views.add')}
                  className="justify-center text-muted-foreground"
                >
                  <Plus aria-hidden="true" />
                </SidebarMenuButton>
              </DropdownMenuTrigger>
              <DropdownMenuContent side="right" align="start" className="w-72">
                <UnusedViewItems views={unused} />
              </DropdownMenuContent>
            </DropdownMenu>
          </SidebarMenuItem>
        )}
      </SidebarMenu>
    </>
  )
}

/**
 * The same views while the sidebar is folded to icons: one icon each, named
 * by its tooltip, under the tree's branches. The service is read from the
 * request its page already made.
 */
export function CompactServiceViews({ slug }: { slug: string }) {
  const service = useQuery({
    ...getProjectBySlugOptions({ path: { slug } }),
    staleTime: 60_000,
    retry: false,
  })
  if (!service.data) return null
  return <CompactViews service={service.data} />
}
