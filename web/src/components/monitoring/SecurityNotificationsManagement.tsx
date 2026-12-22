// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getSecurityNotificationsOptions,
  getSecurityNotificationsQueryKey,
  updateSecurityNotificationsMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  SecurityNotificationDestinationResponse,
  SecurityNotificationEventResponse,
} from '@/api/client/types.gen'
import { AdminOnlyNote } from '@/components/ui/admin-only-note'
import { Badge } from '@/components/ui/badge'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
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
import {
  securityNotificationLosses,
  securityNotificationsGap,
} from './security-notifications'

const linkClass = 'font-medium underline underline-offset-4'

/**
 * Who receives security notifications, and which events send one, each with
 * its switch. Rendered whether or not a provider exists: without one, both
 * stay visible under a callout that says what is missing and links to the
 * provider setup.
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
    meta: { errorTitle: 'Failed to change the security notifications' },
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

  const approve = (
    destination: SecurityNotificationDestinationResponse,
    approved: boolean
  ) =>
    update.mutate(
      { body: { destinations: [{ key: destination.key, approved }] } },
      {
        onSuccess: () =>
          toast.success(
            approved
              ? `${destination.name} receives security notifications`
              : `${destination.name} no longer receives security notifications`
          ),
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
  const forbidden = isForbiddenRead(query.error)
  const retry = forbidden ? undefined : () => void query.refetch()
  // Lost access replaces the switches even when some are cached: the user
  // can no longer read them, let alone change them.
  if (query.isError && (!query.data || forbidden)) {
    return (
      <ReadFailure
        resource="Security notifications"
        error={query.error}
        onRetry={retry}
        retrying={query.isFetching}
      />
    )
  }

  const data = query.data
  const gap = securityNotificationsGap(data)
  const losses = securityNotificationLosses(data)

  return (
    <div className="space-y-4">
      {/* A failed background refresh keeps the switches, and says so. */}
      {query.isError && (
        <ReadFailure
          resource="Security notifications"
          error={query.error}
          cached
          onRetry={retry}
          retrying={query.isFetching}
        />
      )}
      {gap && (
        <Callout tone="warning" title={gap.title}>
          {gap.reason}.{' '}
          {gap.addsProvider ? (
            <>
              <Link
                to={
                  returnTo
                    ? withReturnTo(gap.setupPath, returnTo)
                    : gap.setupPath
                }
                className={linkClass}
              >
                Add a notification provider
              </Link>
              , then choose it below.
            </>
          ) : (
            'Choose who receives them below.'
          )}
        </Callout>
      )}
      {losses && (
        <Callout tone="warning" title="Some security notifications were lost">
          {losses}
        </Callout>
      )}
      {!canManage && (
        <AdminOnlyNote
          action="change security notifications"
          role={currentRole}
        />
      )}
      <Card>
        <CardHeader>
          <CardTitle>Who receives them</CardTitle>
          <CardDescription>
            They include names, email and IP addresses. Notification routes do
            not apply.
          </CardDescription>
        </CardHeader>
        <CardContent className="divide-y p-0">
          {data.destinations.length === 0 && (
            <p className="p-4 text-sm text-muted-foreground">
              No notification provider yet. For example, an email provider for
              your security contacts.
            </p>
          )}
          {data.destinations.map((destination) => (
            <div
              key={destination.key}
              className="flex items-start justify-between gap-4 p-4"
            >
              <div className="flex min-w-0 flex-wrap items-center gap-2">
                <span className="font-medium [overflow-wrap:anywhere]">
                  {destination.name}
                </span>
                {destination.destination_type !== 'cloud' && (
                  <Badge variant="outline">
                    {destination.destination_type}
                  </Badge>
                )}
                {!destination.enabled && (
                  <Badge variant="warning-subtle">Disabled</Badge>
                )}
              </div>
              <Switch
                checked={destination.approved}
                onCheckedChange={(checked) => approve(destination, checked)}
                disabled={!canManage || update.isPending}
                aria-label={`${destination.approved ? 'Stop sending' : 'Send'} security notifications to ${destination.name}`}
              />
            </div>
          ))}
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>What is sent</CardTitle>
          <CardDescription>
            One that waits during a restart or a long outage is lost. The{' '}
            <Link to="/audit-logs" className={linkClass}>
              audit log
            </Link>{' '}
            keeps every event.
          </CardDescription>
        </CardHeader>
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
                disabled={
                  !canManage || !event.can_be_turned_off || update.isPending
                }
                aria-label={`${event.enabled ? 'Turn off' : 'Turn on'} ${event.label}`}
              />
            </div>
          ))}
        </CardContent>
      </Card>
    </div>
  )
}
