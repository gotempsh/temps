// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getProjectBySlugOptions,
  getProjectsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { AgentHandoffButton } from '@/components/agent-handoff/AgentHandoffButton'
import { AiAssistantButton } from '@/components/ai/AiAssistantButton'
import { BackupAlertsButton } from '@/components/dashboard/BackupAlertsButton'
import { FeatureMaturityBadge } from '@/components/feature-maturity/FeatureMaturityBadge'
import { OperationsTray } from '@/components/operations/OperationsTray'
import {
  ServiceIcon,
  type ServiceIconProps,
} from '@/components/project/ServiceIcon'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { featureKeyForPath } from '@/lib/feature-maturity'
import { useText } from '@/i18n'
import { useConsoleExtensions } from '@temps-sdk/console-kit'
import { useQuery } from '@tanstack/react-query'
import { Check, ChevronsUpDown, Plus } from 'lucide-react'
import React, { useMemo, useState } from 'react'
import { Link, useLocation, useNavigate } from 'react-router'
import {
  Breadcrumb,
  BreadcrumbItem,
  BreadcrumbLink,
  BreadcrumbList,
  BreadcrumbPage,
  BreadcrumbSeparator,
} from '../ui/breadcrumb'
import {
  Command,
  CommandEmpty,
  CommandGroup,
  CommandInput,
  CommandItem,
  CommandList,
  CommandSeparator,
} from '../ui/command'
import { Popover, PopoverContent, PopoverTrigger } from '../ui/popover'
import { Separator } from '../ui/separator'
import { SidebarTrigger } from '../ui/sidebar'

export function ProjectSwitcher({
  currentSlug,
  label,
  service,
}: {
  currentSlug: string
  label: string
  /** The current project, for its icon beside the label. */
  service?: ServiceIconProps['service']
}) {
  const t = useText('shell')
  const navigate = useNavigate()
  const [open, setOpen] = useState(false)
  const { data } = useQuery({
    ...getProjectsOptions({ query: { page: 1, per_page: 100 } }),
    enabled: open,
  })
  const projects = useMemo(
    () =>
      (data?.projects ?? [])
        .slice()
        .sort((a, b) =>
          a.name.localeCompare(b.name, undefined, { sensitivity: 'base' })
        ),
    [data?.projects]
  )

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <PopoverTrigger asChild>
        <button
          type="button"
          aria-label={t('switcher.label', { name: label })}
          className="inline-flex min-w-0 max-w-full items-center gap-1.5 rounded-md px-1.5 py-0.5 text-sm font-normal text-foreground transition-colors hover:bg-accent"
        >
          {service && <ServiceIcon service={service} size="xxs" />}
          <span className="max-w-[120px] truncate sm:max-w-[200px] lg:max-w-[280px]">
            {label}
          </span>
          <ChevronsUpDown className="size-3.5 shrink-0 text-muted-foreground" />
        </button>
      </PopoverTrigger>
      <PopoverContent
        className="w-[280px] p-0"
        align="start"
        side="bottom"
        sideOffset={6}
      >
        <Command>
          <CommandInput placeholder={t('switcher.find')} />
          <CommandList>
            <CommandEmpty>{t('switcher.empty')}</CommandEmpty>
            <CommandGroup>
              {projects.map((p) => {
                const isCurrent = p.slug === currentSlug
                return (
                  <CommandItem
                    key={p.id}
                    value={`${p.name} ${p.slug}`}
                    onSelect={() => {
                      setOpen(false)
                      if (!isCurrent) {
                        navigate(`/projects/${p.slug}`)
                      }
                    }}
                  >
                    <ServiceIcon service={p} size="xs" />
                    <span className="flex-1 truncate">{p.name}</span>
                    {isCurrent && (
                      <Check className="size-4 text-muted-foreground" />
                    )}
                  </CommandItem>
                )
              })}
            </CommandGroup>
            <CommandSeparator />
            <CommandGroup>
              <CommandItem
                onSelect={() => {
                  setOpen(false)
                  navigate('/projects/new')
                }}
              >
                <Plus className="size-4" />
                <span>{t('switcher.new')}</span>
              </CommandItem>
            </CommandGroup>
          </CommandList>
        </Command>
      </PopoverContent>
    </Popover>
  )
}

/** Whether `href` leads to the project `slug` or one of its pages. */
function linksToProject(href: string | undefined, slug: string) {
  const path = `/projects/${slug}`
  return (
    href !== undefined &&
    (href === path ||
      href.startsWith(`${path}/`) ||
      href.startsWith(`${path}?`))
  )
}

/**
 * The page's breadcrumb trail; a project's crumb is its switcher.
 *
 * The project's icon comes from the route: the project is looked up by the
 * URL's slug with the project page's own query, so it is read from that
 * page's cache. Only one crumb shows it: the first that names the project
 * and links into it, else the first that names it. A group or environment
 * crumb that shares the project's slug never gets it.
 */
export function HeaderBreadcrumbs() {
  const { breadcrumbs } = useBreadcrumbs()
  const location = useLocation()

  const projectSlugMatch = location.pathname.match(/^\/projects\/([^/]+)/)
  const projectSlug =
    projectSlugMatch &&
    !['new', 'import-wizard', 'import'].includes(projectSlugMatch[1])
      ? projectSlugMatch[1]
      : null
  const { data: project } = useQuery({
    ...getProjectBySlugOptions({ path: { slug: projectSlug ?? '' } }),
    enabled: projectSlug !== null,
  })

  const isProjectCrumb = (item: { label: string; href?: string }) =>
    projectSlug !== null &&
    (item.label === projectSlug || item.href === `/projects/${projectSlug}`)
  const linkedCrumb =
    projectSlug === null
      ? -1
      : breadcrumbs.findIndex(
          (item) =>
            isProjectCrumb(item) && linksToProject(item.href, projectSlug)
        )
  const iconCrumb =
    linkedCrumb !== -1 ? linkedCrumb : breadcrumbs.findIndex(isProjectCrumb)

  return (
    <Breadcrumb className="min-w-0">
      <BreadcrumbList className="flex-nowrap min-w-0">
        {breadcrumbs.map((item, index) => {
          const isLast = index === breadcrumbs.length - 1
          return (
            <React.Fragment key={index}>
              <BreadcrumbItem className="min-w-0">
                {projectSlug !== null && isProjectCrumb(item) ? (
                  <ProjectSwitcher
                    currentSlug={projectSlug}
                    label={item.label}
                    service={index === iconCrumb ? project : undefined}
                  />
                ) : !isLast ? (
                  <BreadcrumbLink asChild href={item.href ?? '#'}>
                    <Link
                      to={item.href ?? '#'}
                      className="block max-w-[120px] truncate sm:max-w-[200px] lg:max-w-[260px]"
                    >
                      {item.label}
                    </Link>
                  </BreadcrumbLink>
                ) : (
                  <BreadcrumbPage className="block max-w-[160px] truncate sm:max-w-[280px] lg:max-w-[360px]">
                    {item.label}
                  </BreadcrumbPage>
                )}
              </BreadcrumbItem>
              {!isLast && <BreadcrumbSeparator />}
            </React.Fragment>
          )
        })}
      </BreadcrumbList>
    </Breadcrumb>
  )
}

export function Header() {
  const location = useLocation()
  // Extension-provided header actions (e.g. EE's SRE Copilot), rendered
  // leftmost in the top-right control cluster.
  const { headerActions } = useConsoleExtensions()
  const featureKey = featureKeyForPath(location.pathname)

  return (
    <header className="flex h-16 shrink-0 items-center gap-2 border-b px-4">
      <div className="flex w-full min-w-0 items-center justify-between gap-2">
        <div className="flex min-w-0 items-center overflow-hidden">
          <SidebarTrigger className="-ml-1 shrink-0" />
          <Separator orientation="vertical" className="mr-2 h-4 shrink-0" />
          <HeaderBreadcrumbs />
          <FeatureMaturityBadge featureKey={featureKey} className="ml-2" />
        </div>
        <div className="ml-auto flex shrink-0 items-center space-x-0 sm:space-x-2">
          {headerActions?.map((action) => (
            <React.Fragment key={action.id}>{action.element}</React.Fragment>
          ))}
          {/* One button stands here: the assistant. Everything else is in the
              command palette (⌘K) or on its own page. The others show
              themselves only while they have something to say: a handoff on
              pages that declared what they are showing, work running or
              waiting for review, and a backup that is overdue or stalled. */}
          <AgentHandoffButton />
          <AiAssistantButton />
          <OperationsTray />
          <BackupAlertsButton />
        </div>
      </div>
    </header>
  )
}
