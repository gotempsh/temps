// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { SecurityNotificationsResponse } from '@/api/client/types.gen'

/** Where the "add a provider" link goes when the server names no path. */
const DEFAULT_SETUP_PATH = '/settings/notifications/new'

/**
 * What the onboarding callout says when security notifications would reach
 * nobody, or `null` when every severity they use reaches a destination.
 */
export function securityNotificationsGap(data: SecurityNotificationsResponse): {
  title: string
  reason: string
  setupPath: string
  addsProvider: boolean
} | null {
  if (data.configured) return null
  const setupPath = data.setup_path ?? DEFAULT_SETUP_PATH
  // A route for one severity and not the other still delivers some.
  const someDelivered = data.delivery.some((delivery) => delivery.configured)
  return {
    title: someDelivered
      ? 'Some security notifications have no destination'
      : "Security notifications won't reach anyone yet",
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
      `${data.dropped_events} dropped before reaching the notifier (queue full or notifier stopped)`,
    data.undelivered_events > 0 &&
      `${data.undelivered_events} reached no destination`,
    data.failed_events > 0 && `${data.failed_events} failed with an error`,
  ].filter((part): part is string => typeof part === 'string')
  if (parts.length === 0) return null
  return `Since the server started: ${parts.join(', ')}. The audit log still records every event.`
}
