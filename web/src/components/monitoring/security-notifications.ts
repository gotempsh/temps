// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  SecurityNotificationDestinationResponse,
  SecurityNotificationsResponse,
} from '@/api/client/types.gen'

/** Where the "add a provider" link goes when the server names no path. */
const DEFAULT_SETUP_PATH = '/settings/notifications/new'

/** The page that holds the approved Temps Cloud, when it is not connected. */
const CLOUD_PATH = '/settings/cloud'

/** This page: the server names it when choosing a destination is enough. */
const SECURITY_TAB_PATH = '/settings/notifications?tab=security'

/**
 * What the onboarding callout says when security notifications would reach
 * nobody, or `null` when an approved destination receives them.
 */
export function securityNotificationsGap(data: SecurityNotificationsResponse): {
  title: string
  reason: string
  setupPath: string
  /** What the link says and what to do after it; `null` when the destination
   * is chosen in the list below. */
  action: { label: string; then: string } | null
} | null {
  if (data.configured) return null
  const setupPath = data.setup_path ?? DEFAULT_SETUP_PATH
  return {
    title: "Security notifications won't reach anyone yet",
    reason: data.reason ?? 'No notification provider is configured',
    setupPath,
    action: setupAction(setupPath),
  }
}

function setupAction(
  setupPath: string
): { label: string; then: string } | null {
  if (setupPath === SECURITY_TAB_PATH) return null
  if (setupPath.startsWith(DEFAULT_SETUP_PATH)) {
    return {
      label: 'Add a provider',
      then: ', then choose it below.',
    }
  }
  if (setupPath === CLOUD_PATH) {
    return {
      label: 'Connect Temps Cloud',
      then: ' and turn on its notifications.',
    }
  }
  return { label: 'Enable a provider', then: ' approved below.' }
}

/** What approving `destination` did: a disabled one still receives nothing. */
export function approvedMessage(
  destination: SecurityNotificationDestinationResponse
): string {
  if (destination.enabled) {
    return `${destination.name} receives security notifications`
  }
  const remedy =
    destination.destination_type === 'cloud'
      ? 'Connect it and turn on its notifications'
      : 'Enable it'
  return `${destination.name} is approved. ${remedy} to receive security notifications.`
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
    data.partly_delivered_events > 0 &&
      `${data.partly_delivered_events} did not reach every approved destination or recipient`,
    data.failed_events > 0 && `${data.failed_events} failed with an error`,
  ].filter((part): part is string => typeof part === 'string')
  if (parts.length === 0) return null
  return `Since the server started: ${parts.join(', ')}. Check the audit log for them.`
}
