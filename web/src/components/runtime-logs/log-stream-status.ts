// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { LogStreamStatus } from '@/hooks/logStreamConnection'

/**
 * The one status shown for the streams merged in "All containers" mode: any
 * open stream means there is something to read, and only when none is open do
 * failures become the answer. Which sources are down is reported apart, so a
 * failed one still shows while the others keep streaming.
 */
export function mergedStreamStatus(
  streams: readonly LogStreamStatus[]
): LogStreamStatus {
  for (const status of [
    'connected',
    // Still dialing or waiting to redial, so this is not the final answer yet.
    'reconnecting',
    'connecting',
    'error',
  ] as const) {
    if (streams.includes(status)) return status
  }
  return 'complete'
}

/** What the status line calls the stream: "Live" only while it is open. */
export function streamLabel(
  status: LogStreamStatus,
  nothingToStream: boolean
): string {
  if (nothingToStream) return 'Not streaming'
  switch (status) {
    case 'connected':
      return 'Live'
    case 'connecting':
      return 'Connecting'
    case 'reconnecting':
      return 'Reconnecting'
    case 'complete':
      return 'Ended'
    case 'error':
      return 'Disconnected'
  }
}

/**
 * What an empty log pane says, so blank never means "something may be broken".
 * `null` while a connection alert above the pane already explains it.
 */
export function logPaneEmptyMessage({
  mode,
  status,
  totalLines,
  noContainers,
  allContainers,
}: {
  mode: 'live' | 'pause' | 'interval'
  status: LogStreamStatus
  totalLines: number
  noContainers: boolean
  allContainers: boolean
}): string | null {
  if (noContainers) return 'No containers are running in this environment.'
  if (totalLines > 0) return 'No lines match the selected levels.'
  if (mode === 'pause') return 'Paused. Switch to Live to stream logs.'
  if (mode === 'interval') return 'No log lines in this window yet.'
  if (status !== 'connected') return null
  return allContainers
    ? 'Connected. Waiting for these containers to write a log line.'
    : 'Connected. Waiting for this container to write a log line.'
}
