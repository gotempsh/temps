// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getNotificationDeliveryCoverageOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  NotificationDeliveryCoverageResponse,
  NotificationSource,
} from '@/api/client/types.gen'
import { Skeleton } from '@/components/ui/skeleton'
import { locationPath, withReturnTo } from '@/lib/safe-return-to'
import { coverageQuery } from './notificationRouteUtils'
import { Callout } from '@temps-sdk/ds'
import { useQuery } from '@tanstack/react-query'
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

  if (
    coverage.isPending ||
    (environmentDependent && everyEnvironment.isPending)
  ) {
    return <Skeleton className="h-14 w-full" />
  }
  if (coverage.isError || (environmentDependent && everyEnvironment.isError)) {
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
      returnTo={locationPath(location)}
      onLeave={onLeave}
      scoped={projectId !== undefined || source !== undefined}
    />
  )
}

export function CoverageMessage({
  coverage,
  everyEnvironment,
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
        {coverage.reason ?? 'No notification destination is configured'}.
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
  if (
    everyEnvironment &&
    everyEnvironment.provider_ids.length < coverage.provider_ids.length
  ) {
    if (!everyEnvironment.configured) {
      return (
        <Callout tone="warning" title="Only some environments notify anyone">
          {capitalize(coverage.severity)} notifications go to {destinations}{' '}
          only from the environments a route selects. Alerts from other
          environments of this project, or with no environment, reach no one.
          Review {routesLink}, or pick the environment this rule watches.
        </Callout>
      )
    }
    return (
      <p className="text-sm text-muted-foreground">
        {capitalize(coverage.severity)} notifications go to{' '}
        {describeDestinations(everyEnvironment)} from every environment of this
        project, and to up to {destinations} from the environments a route
        selects, set in {routesLink}.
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
