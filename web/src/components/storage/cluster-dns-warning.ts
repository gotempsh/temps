// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ServiceClusterDnsStatus } from '@/api/client'

/** What the console says about a container that cannot use cluster DNS. */
export interface ClusterDnsWarning {
  title: string
  /** The server's reason: names the service and the node. */
  detail: string
  /**
   * The one thing that fixes it, or `null` when the server named none: when a
   * new container would not see the data, or that could not be checked,
   * `detail` says what to do instead.
   */
  remedy: string | null
}

/** What fixes a container without the cluster resolver, per server `action`. */
function remedyFor(action: ServiceClusterDnsStatus['action']): string | null {
  switch (action) {
    case 'stop_and_start_service':
      return 'Stop and Start the service to recreate the container (data is kept).'
    case 'recreate_container':
      return 'Recreate the container to fix it; restarting keeps the old resolver. Mount its existing data volume in the new container at the same path, with the same PGDATA. Dump the database first.'
    case null:
    case undefined:
      return null
  }
}

/**
 * The warning for `status`, or `null` when there is nothing to warn about:
 * the container resolves overlay addresses, cluster DNS is off, the
 * service's backups do not run in its container, or the container's
 * resolver could not be read (the backup then reports what its own
 * connection check finds).
 */
export function clusterDnsWarning(
  status: ServiceClusterDnsStatus | undefined
): ClusterDnsWarning | null {
  if (!status) return null
  const detail = status.reason ?? ''
  switch (status.state) {
    case 'created_before_cluster_dns':
      return {
        title: 'Backups cannot reach overlay addresses',
        detail,
        remedy: remedyFor(status.action),
      }
    case 'ready':
    case 'disabled':
    case 'not_needed':
    case 'unknown':
      return null
  }
}

/**
 * Whether the service's cluster DNS status must be read again after its
 * status changed from `previous` to `current`: once it is running again, its
 * container may be a new one (Stop then Start recreates a container that
 * lacked the resolver), so the cached answer may be stale. Only a change into
 * `running` counts, so a Start that waits for readiness is read once it is up.
 */
export function clusterDnsNeedsRecheck(
  previous: string | undefined,
  current: string | undefined
): boolean {
  return previous !== undefined && previous !== current && current === 'running'
}
