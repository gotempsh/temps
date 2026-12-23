// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getEnvironmentsOptions,
  getNotificationDeliveryCoverageOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  NotificationDeliveryCoverageResponse,
  NotificationSource,
} from '@/api/client/types.gen'
import { Skeleton } from '@/components/ui/skeleton'
import { locationPath, withReturnTo } from '@/lib/safe-return-to'
import { coverageQuery, environmentsToCheck } from './notificationRouteUtils'
import { Callout } from '@temps-sdk/ds'
import { useQueries, useQuery } from '@tanstack/react-query'
import { Link, useLocation } from 'react-router'

interface NotificationCoverageNoticeProps {
  /** Notification severity the rule fires at (what routes match on). */
  severity: string
  /** Project the rule belongs to, so routes filtered on other projects don't count. */
  projectId?: number
  /**
   * Environment the rule's notifications carry: an id, `'none'` when they
   * never carry one, or absent when it depends on the event.
   */
  environment?: number | 'none'
  /** Kind of notification the rule sends, so routes filtered on other kinds don't count. */
  source?: NotificationSource
  /** Runs before leaving for provider/route setup, e.g. to save a draft. */
  onLeave?: () => void
}

const linkClass = 'font-medium underline underline-offset-4'

/**
 * Tells the author of an alert rule whether its notifications would reach
 * anyone. Providers and routes are instance-wide while rules are per project,
 * so without this a rule can be saved that silently never delivers.
 */
export function NotificationCoverageNotice({
  severity,
  projectId,
  environment,
  source,
  onLeave,
}: NotificationCoverageNoticeProps) {
  const location = useLocation()
  const coverage = useQuery({
    ...getNotificationDeliveryCoverageOptions({
      query: coverageQuery({ severity, projectId, environment, source }),
    }),
  })
  // When the environment depends on the event, a route narrowed to one
  // environment counts above but misses the others: ask what every
  // environment (and events without one) still reaches.
  const environmentDependent =
    environment === undefined && projectId !== undefined
  const everyEnvironment = useQuery({
    ...getNotificationDeliveryCoverageOptions({
      query: coverageQuery({
        severity,
        projectId,
        environment: 'none',
        source,
      }),
    }),
    enabled: environmentDependent,
  })
  // Each alert carries one environment and reaches only the routes of that
  // one, so ask per environment rather than adding them up.
  const environments = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: projectId ?? 0 } }),
    enabled: environmentDependent,
  })
  const { checked: checkedEnvironments, unchecked: uncheckedEnvironments } =
    environmentsToCheck(environmentDependent ? (environments.data ?? []) : [])
  const perEnvironment = useQueries({
    queries: checkedEnvironments.map((env) =>
      getNotificationDeliveryCoverageOptions({
        query: coverageQuery({
          severity,
          projectId,
          environment: env.id,
          source,
        }),
      })
    ),
  })

  const environmentsPending =
    environmentDependent &&
    (everyEnvironment.isPending ||
      environments.isPending ||
      perEnvironment.some((query) => query.isPending))
  const environmentsFailed =
    environmentDependent &&
    (everyEnvironment.isError ||
      environments.isError ||
      perEnvironment.some((query) => query.isError))
  if (coverage.isPending || environmentsPending) {
    return <Skeleton className="h-14 w-full" />
  }
  if (coverage.isError || environmentsFailed) {
    return (
      <p className="text-sm text-muted-foreground">
        Could not check whether this rule will notify anyone. Review{' '}
        <Link to="/settings/notifications" className={linkClass}>
          notification providers and routes
        </Link>
        .
      </p>
    )
  }
  return (
    <CoverageMessage
      coverage={coverage.data}
      everyEnvironment={
        environmentDependent ? everyEnvironment.data : undefined
      }
      environments={
        environmentDependent
          ? checkedEnvironments.flatMap((env, index) => {
              const data = perEnvironment[index]?.data
              return data ? [{ name: env.name, coverage: data }] : []
            })
          : undefined
      }
      uncheckedEnvironments={uncheckedEnvironments}
      returnTo={locationPath(location)}
      onLeave={onLeave}
      scoped={projectId !== undefined || source !== undefined}
    />
  )
}

/** What alerts from one environment of the project reach. */
export interface EnvironmentCoverage {
  name: string
  coverage: NotificationDeliveryCoverageResponse
}

export function CoverageMessage({
  coverage,
  everyEnvironment,
  environments,
  uncheckedEnvironments = 0,
  returnTo,
  onLeave,
  scoped = false,
}: {
  coverage: NotificationDeliveryCoverageResponse
  /**
   * What a notification from an environment no route selects (or with none)
   * reaches, when the rule's environment depends on the event. `coverage`
   * then counts routes narrowed to one environment, which no single event
   * reaches all of.
   */
  everyEnvironment?: NotificationDeliveryCoverageResponse
  /**
   * What alerts from each environment of the project reach, when the rule's
   * environment depends on the event. `coverage` then adds up routes of
   * different environments, which no single alert reaches all of.
   */
  environments?: EnvironmentCoverage[]
  /** Environments of the project beyond those in `environments`, not checked. */
  uncheckedEnvironments?: number
  returnTo: string
  onLeave?: () => void
  /** Coverage was asked for this rule's project or kind, not all of them. */
  scoped?: boolean
}) {
  if (!coverage.configured) {
    const setupPath = coverage.setup_path ?? '/settings/notifications/new'
    const addsProvider = setupPath.startsWith('/settings/notifications/new')
    return (
      <Callout tone="warning" title="This rule won't notify anyone yet">
        {coverage.reason ?? 'No notification destination is configured'}.{' '}
        {scoped
          ? 'No route forwards this project and kind of alert.'
          : 'Providers and routes apply to all projects.'}{' '}
        <Link
          to={withReturnTo(setupPath, returnTo)}
          onClick={onLeave}
          className={linkClass}
        >
          {addsProvider ? 'Add a notification provider' : 'Review routes'}
        </Link>{' '}
        and you will come back here with this form as you left it.
      </Callout>
    )
  }
  const destinations = describeDestinations(coverage)
  const routesLink = (
    <Link
      to="/settings/notifications?tab=routes"
      onClick={onLeave}
      className={linkClass}
    >
      notification routes
    </Link>
  )
  if (everyEnvironment && environments) {
    const unchecked =
      uncheckedEnvironments > 0 ? (
        <p className="mt-1">
          {uncheckedEnvironments} more{' '}
          {uncheckedEnvironments === 1
            ? 'environment was'
            : 'environments were'}{' '}
          not checked; review {routesLink} for them.
        </p>
      ) : null
    const rows: EnvironmentCoverage[] = [
      ...(environments ?? []),
      { name: 'No environment', coverage: everyEnvironment },
    ]
    if (
      uncheckedEnvironments > 0 ||
      !rows.every((row) => sameDestinations(row.coverage, rows[0].coverage))
    ) {
      const someReachNoOne = rows.some((row) => !reachesAnyone(row.coverage))
      const list = (
        <ul className="mt-1 space-y-0.5">
          {rows.map((row) => (
            <li key={row.name} className="[overflow-wrap:anywhere]">
              <span className="font-medium">{row.name}</span>:{' '}
              {reachesAnyone(row.coverage)
                ? describeDestinations(row.coverage)
                : 'no one'}
            </li>
          ))}
        </ul>
      )
      return someReachNoOne ? (
        <Callout tone="warning" title="Only some environments notify anyone">
          Each {coverage.severity} alert goes only to the destinations of its
          own environment. Review {routesLink}, or pick the environment this
          rule watches.
          {list}
          {unchecked}
        </Callout>
      ) : (
        <div className="text-sm text-muted-foreground">
          Each {coverage.severity} alert goes only to the destinations of its
          own environment, set in {routesLink}:{list}
          {unchecked}
        </div>
      )
    }
    return (
      <p className="text-sm text-muted-foreground">
        {capitalize(coverage.severity)} notifications go to{' '}
        {describeDestinations(rows[0].coverage)} from every environment of this
        project, set in {routesLink}.
      </p>
    )
  }
  return (
    <p className="text-sm text-muted-foreground">
      {capitalize(coverage.severity)} notifications go to {destinations}, set in{' '}
      {routesLink}
      {scoped ? ' for this project.' : ' (all projects).'}
    </p>
  )
}

function reachesAnyone(coverage: NotificationDeliveryCoverageResponse) {
  return coverage.provider_ids.length > 0 || coverage.cloud_delivery
}

function sameDestinations(
  a: NotificationDeliveryCoverageResponse,
  b: NotificationDeliveryCoverageResponse
) {
  const left = [...a.provider_ids].sort((x, y) => x - y)
  const right = [...b.provider_ids].sort((x, y) => x - y)
  return (
    a.cloud_delivery === b.cloud_delivery &&
    left.length === right.length &&
    left.every((id, index) => id === right[index])
  )
}

function describeDestinations(
  coverage: NotificationDeliveryCoverageResponse
): string {
  const providerCount = coverage.provider_ids.length
  return [
    providerCount > 0 &&
      `${providerCount} ${providerCount === 1 ? 'provider' : 'providers'}`,
    coverage.cloud_delivery && 'Temps Cloud',
  ]
    .filter(Boolean)
    .join(' and ')
}

function capitalize(value: string): string {
  return value.charAt(0).toUpperCase() + value.slice(1)
}
