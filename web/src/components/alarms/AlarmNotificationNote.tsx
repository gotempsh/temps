// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AlarmNotificationResponse } from '@/api/client'
import { format, formatDistanceToNow } from 'date-fns'
import { BellRing, TriangleAlert } from 'lucide-react'
import { Link } from 'react-router'

/** Where an operator fixes a notification that reached nobody. */
const DESTINATIONS = '/settings/notifications'

/**
 * Under an alarm's status: that nobody was told about it, and why. Nothing
 * when its notification was delivered or it has none.
 */
export function AlarmNotificationNote({
  notification,
}: {
  notification: AlarmNotificationResponse | null | undefined
}) {
  switch (notification?.status) {
    case 'failed':
    case 'no_destination':
      return (
        <span
          className="flex items-center gap-1 text-[11px] text-destructive"
          title={notification.reason ?? undefined}
        >
          <TriangleAlert className="h-3 w-3 shrink-0" />
          <span>
            {undeliveredLabel(notification)}{' '}
            <Link to={DESTINATIONS} className="underline underline-offset-2">
              Check destinations
            </Link>
          </span>
        </span>
      )
    case 'pending':
      return (
        <span
          className="flex items-center gap-1 text-[11px] text-muted-foreground"
          title={pendingTitle(notification)}
        >
          <BellRing className="h-3 w-3 shrink-0" />
          {notification.attempts > 0 ? 'Retrying' : 'Notifying'}
          {nextAttempt(notification)}
        </span>
      )
    case 'throttled':
      return (
        <span
          className="flex items-center gap-1 text-[11px] text-muted-foreground"
          title={notification.reason ?? undefined}
        >
          <BellRing className="h-3 w-3 shrink-0" />
          Not repeated
        </span>
      )
    default:
      return null
  }
}

function undeliveredLabel(notification: AlarmNotificationResponse): string {
  if (notification.status === 'no_destination') {
    return 'No destination to notify.'
  }
  return notification.kind === 'resolved'
    ? 'Recovery not delivered.'
    : 'Notification not delivered.'
}

function pendingTitle(notification: AlarmNotificationResponse): string {
  const parts = [
    notification.reason,
    notification.attempts > 0 ? `Attempts: ${notification.attempts}` : null,
    notification.next_attempt_at
      ? `Next: ${format(new Date(notification.next_attempt_at), 'PPpp')}`
      : null,
  ]
  return parts.filter(Boolean).join('. ')
}

function nextAttempt(notification: AlarmNotificationResponse): string {
  if (!notification.next_attempt_at) return ''
  const next = new Date(notification.next_attempt_at)
  if (next.getTime() <= Date.now()) return ' now'
  return ` ${formatDistanceToNow(next, { addSuffix: true })}`
}
