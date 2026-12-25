// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import type { ProjectResponse } from '@/api/client'
import { useQuery } from '@tanstack/react-query'
import { useState } from 'react'
import {
  hasAnalyticsEventsOptions,
  hasErrorGroupsOptions,
  hasTracesOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { Link, useLocation } from 'react-router'
import { PageHeader } from '@/components/layout/PageContainer'
import { Button } from '@/components/ui/button'
import { CopySetupPromptButton } from '@/components/project/setup/PlainHttpSetup'
import { Badge } from '@/components/ui/badge'
import { Skeleton } from '@/components/ui/skeleton'
import { ProjectEnvironmentSelect } from '@/components/project-frame/ProjectEnvironmentBar'
import { useProjectEnvironment } from '@/components/project-frame/project-environment-context'
import { AddMonitoredEnvironmentDialog } from '@/components/project/AddMonitoredEnvironmentDialog'
import { ServiceIcon } from '@/components/project/ServiceIcon'
import {
  ArrowRight,
  BarChart3,
  Plus,
  ShieldAlert,
  GitFork,
  ScrollText,
} from 'lucide-react'

export function MonitoringProjectOverview({
  project,
}: {
  project: ProjectResponse
}) {
  const analytics = useQuery(
    hasAnalyticsEventsOptions({ path: { project_id: project.id } })
  )
  const errors = useQuery(
    hasErrorGroupsOptions({ path: { project_id: project.id } })
  )
  const traces = useQuery(
    hasTracesOptions({ path: { project_id: project.id } })
  )
  const base = `/projects/${project.slug}`
  const integrations = [
    {
      feature: 'analytics' as const,
      title: 'Analytics',
      description: 'See who visits your site and which pages they use.',
      icon: BarChart3,
      query: analytics,
      received: analytics.data?.has_events,
      setup: 'analytics/setup',
      view: 'analytics',
    },
    {
      feature: 'errors' as const,
      title: 'Error tracking',
      description: 'Find app errors and see what went wrong.',
      icon: ShieldAlert,
      query: errors,
      received: errors.data?.has_error_groups,
      setup: 'errors/setup',
      view: 'errors',
    },
    {
      feature: 'traces' as const,
      title: 'OpenTelemetry',
      description: 'Find slow steps in your app. Uses OpenTelemetry.',
      icon: GitFork,
      query: traces,
      received: traces.data?.has_traces,
      setup: 'traces#traces-setup',
      view: 'traces',
    },
    {
      feature: 'logs' as const,
      title: 'Logs',
      description: 'Search your app logs. Uses OpenTelemetry.',
      icon: ScrollText,
      // No "has logs" probe exists; the logs page shows its own empty state.
      query: undefined,
      received: undefined,
      setup: 'telemetry-logs',
      view: 'telemetry-logs',
    },
  ]
  return (
    <section className="space-y-6" aria-label="Monitoring integrations">
      <PageHeader
        title="Connect your application"
        description="Choose a feature. Copy its prompt into your AI coding tool, or follow the setup guide."
      />
      <div className="divide-y rounded-lg border bg-card">
        {integrations.map(
          ({
            title,
            feature,
            description,
            icon: Icon,
            query,
            received,
            setup,
            view,
          }) => (
            <div
              key={title}
              className="flex flex-wrap items-center justify-between gap-4 p-4"
            >
              <div className="flex items-start gap-3">
                <Icon className="mt-1 size-5 text-muted-foreground" />
                <div>
                  <h2 className="font-medium">{title}</h2>
                  <p className="text-sm text-muted-foreground">{description}</p>
                  <p className="mt-1 text-xs text-muted-foreground">
                    {!query
                      ? 'Send logs over OTLP/HTTP from any stack.'
                      : query.isError
                        ? 'We could not check for data. Try again.'
                        : query.isPending
                          ? 'Checking for data…'
                          : received
                            ? 'Data received'
                            : 'No data yet. Add the setup code to your app.'}
                  </p>
                </div>
              </div>
              <div className="flex flex-wrap items-center gap-2">
                <CopySetupPromptButton project={project} signal={feature} />
                {query?.isError && (
                  <Button
                    variant="outline"
                    size="sm"
                    onClick={() => void query.refetch()}
                  >
                    Retry
                  </Button>
                )}
                <Button variant="outline" asChild>
                  <Link to={`${base}/${received ? view : setup}`}>
                    {received ? 'View data' : 'Set up'}
                    <span className="sr-only"> {title}</span>
                    <ArrowRight className="size-4" />
                  </Link>
                </Button>
              </div>
            </div>
          )
        )}
      </div>
      {project.source_type === 'external' && (
        <div className="flex flex-wrap items-center justify-between gap-3 border-t pt-4">
          <div>
            <p className="font-medium">Hosting is optional</p>
            <p className="text-sm text-muted-foreground">
              Your app can stay where it is. Move it to Temps later and keep
              your data.
            </p>
          </div>
          <Button asChild variant="outline">
            <Link to={`${base}/hosting`}>Add hosting</Link>
          </Button>
        </div>
      )}
      <p className="text-sm text-muted-foreground">
        Want to know if your site goes down?{' '}
        <Link className="underline underline-offset-4" to={`${base}/monitors`}>
          Set up an uptime check
        </Link>
        .
      </p>
    </section>
  )
}

export function MonitoringProjectHeader({
  project,
}: {
  project: ProjectResponse
}) {
  const { pathname } = useLocation()
  const { environments, isPending, isError, retry, select } =
    useProjectEnvironment()
  const [addingEnvironment, setAddingEnvironment] = useState(false)
  return (
    <header className="flex flex-wrap items-center justify-between gap-3 border-b p-4">
      {/* Same landmark as the project bar of hosted services: the pages
          below filter by the environment picked here. */}
      <nav
        aria-label="Project and environment"
        className="flex min-w-0 flex-wrap items-center gap-3"
      >
        <span className="flex min-w-0 items-center gap-2">
          <ServiceIcon service={project} size="sm" />
          <h1 className="truncate font-semibold">{project.name}</h1>
        </span>
        <Badge variant="secondary">External</Badge>
        {isPending ? (
          <Skeleton className="h-8 w-36" />
        ) : isError ? (
          <Button variant="outline" size="sm" onClick={retry}>
            Environments failed to load · Retry
          </Button>
        ) : environments.length === 0 ? (
          <span className="text-sm text-muted-foreground">
            No environments yet
          </span>
        ) : (
          <ProjectEnvironmentSelect />
        )}
        {/* Every DSN belongs to one environment, so monitoring staging
            starts with adding it here, next to where it is picked. */}
        {!isPending && !isError && (
          <Button
            variant="ghost"
            size="sm"
            title="Add an environment and create its DSN"
            onClick={() => setAddingEnvironment(true)}
          >
            <Plus className="size-4" aria-hidden="true" />
            <span className="max-sm:sr-only">Add environment</span>
          </Button>
        )}
      </nav>
      {!pathname.endsWith('/hosting') && (
        <Button asChild variant="outline">
          <Link to={`/projects/${project.slug}/hosting`}>Add hosting</Link>
        </Button>
      )}
      <AddMonitoredEnvironmentDialog
        project={project}
        open={addingEnvironment}
        onOpenChange={setAddingEnvironment}
        onCreated={(environment) => select(environment.slug)}
      />
    </header>
  )
}
