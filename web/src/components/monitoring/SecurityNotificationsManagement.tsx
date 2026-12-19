// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getSecurityNotificationsOptions,
  getSecurityNotificationsQueryKey,
  updateSecurityNotificationsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  SecurityNotificationEventResponse,
  SecurityNotificationsResponse,
} from '@/api/client/types.gen'
import { AdminOnlyNote } from '@/components/ui/admin-only-note'
import { Badge } from '@/components/ui/badge'
import { Card, CardContent } from '@/components/ui/card'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { useCurrentUserRole } from '@/hooks/useCurrentUserRole'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { isForbiddenRead } from '@/lib/read-failure'
import { withReturnTo } from '@/lib/safe-return-to'
import { Callout } from '@temps-sdk/ds'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Link } from 'react-router'
import { toast } from 'sonner'

const linkClass = 'font-medium underline underline-offset-4'

/** Where the "add a provider" link goes when the server names no path. */
const DEFAULT_SETUP_PATH = '/settings/notifications/new'

/**
 * What the onboarding callout says when security notifications would reach
 * nobody, or `null` when every severity they use reaches a destination.
 */
export function securityNotificationsGap(
  data: SecurityNotificationsResponse
): { reason: string; setupPath: string; addsProvider: boolean } | null {
  if (data.configured) return null
  const setupPath = data.setup_path ?? DEFAULT_SETUP_PATH
  return {
    reason: data.reason ?? 'No notification provider is configured',
    setupPath,
    addsProvider: setupPath.startsWith(DEFAULT_SETUP_PATH),
  }
}

/**
 * Counts of events the notifier gave up on since the server started, as one
 * line, or `null` when there are none.
 */
export function securityNotificationLosses(
  data: SecurityNotificationsResponse
): string | null {
  const parts = [
    data.dropped_events > 0 &&
      `${data.dropped_events} dropped because the queue was full`,
    data.undelivered_events > 0 &&
      `${data.undelivered_events} reached no destination`,
    data.failed_events > 0 && `${data.failed_events} failed with an error`,
  ].filter((part): part is string => typeof part === 'string')
  if (parts.length === 0) return null
  return `Since the server started: ${parts.join(', ')}. The audit log still records every event.`
}

/**
 * The security events that notify the instance's administrators, each with
 * its switch. Rendered whether or not a provider exists: without one, the
 * list stays visible under a callout that says what is missing and links to
 * the provider setup.
 */
export function SecurityNotificationsManagement({
  returnTo = null,
}: {
  /** Forwarded to provider setup so it returns to the task. */
  returnTo?: string | null
} = {}) {
  const queryClient = useQueryClient()
  const canManage = useIsInstanceAdmin()
  const currentRole = useCurrentUserRole()
  const query = useQuery({ ...getSecurityNotificationsOptions() })

  const update = useMutation({
    ...updateSecurityNotificationsMutation(),
    meta: { errorTitle: 'Failed to change the security notification' },
    onSuccess: (data) => {
      queryClient.setQueryData(getSecurityNotificationsQueryKey(), data)
      return queryClient.invalidateQueries({
        queryKey: getSecurityNotificationsQueryKey(),
      })
    },
  })

  const toggle = (event: SecurityNotificationEventResponse, enabled: boolean) =>
    update.mutate(
      { body: { events: [{ key: event.key, enabled }] } },
      {
        onSuccess: () =>
          toast.success(`${event.label}: ${enabled ? 'on' : 'off'}`),
      }
    )

  if (query.isPending) {
    return (
      <div className="space-y-3" aria-busy="true">
        {Array.from({ length: 4 }, (_, index) => (
          <Skeleton key={index} className="h-16 w-full" />
        ))}
      </div>
    )
  }
  if (query.isError) {
    return (
      <ReadFailure
        resource="Security notifications"
        error={query.error}
        onRetry={
          isForbiddenRead(query.error) ? undefined : () => void query.refetch()
        }
        retrying={query.isFetching}
      />
    )
  }

  const data = query.data
  const gap = securityNotificationsGap(data)
  const losses = securityNotificationLosses(data)

  return (
    <div className="space-y-4">
      {gap && (
        <Callout
          tone="warning"
          title="Security notifications won't reach anyone yet"
        >
          {gap.reason}. They are sent through the same providers and routes
          as alerts.{' '}
          <Link
            to={returnTo ? withReturnTo(gap.setupPath, returnTo) : gap.setupPath}
            className={linkClass}
          >
            {gap.addsProvider ? 'Add a notification provider' : 'Review routes'}
          </Link>
          .
        </Callout>
      )}
      {losses && (
        <Callout tone="warning" title="Some security notifications were lost">
          {losses}
        </Callout>
      )}
      {!canManage && (
        <AdminOnlyNote action="turn security notifications on or off" role={currentRole} />
      )}
      <Card>
        <CardContent className="divide-y p-0">
          {data.events.map((event) => (
            <div
              key={event.key}
              className="flex items-start justify-between gap-4 p-4"
            >
              <div className="min-w-0 space-y-1">
                <div className="flex flex-wrap items-center gap-2">
                  <span className="font-medium">{event.label}</span>
                  <Badge
                    variant={
                      event.severity === 'critical'
                        ? 'destructive-subtle'
                        : 'warning-subtle'
                    }
                  >
                    {event.severity}
                  </Badge>
                  {!event.can_be_turned_off && (
                    <Badge variant="outline">Always on</Badge>
                  )}
                </div>
                <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
                  {event.description}
                </p>
              </div>
              <Switch
                checked={event.enabled}
                onCheckedChange={(checked) => toggle(event, checked)}
                disabled={!canManage || !event.can_be_turned_off || update.isPending}
                aria-label={`${event.enabled ? 'Turn off' : 'Turn on'} ${event.label}`}
              />
            </div>
          ))}
        </CardContent>
      </Card>
    </div>
  )
}
