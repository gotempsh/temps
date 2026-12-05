// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ServiceClusterDnsStatus } from '@/api/client'

/** What the console says about a container that cannot use cluster DNS. */
export interface ClusterDnsWarning {
  title: string
  /** The server's reason: names the service and the node. */
  detail: string
  /** The one thing that fixes it, or `null` when nothing in Temps does. */
  remedy: string | null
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
        remedy:
          'Recreate the container to fix it; restarting keeps the old resolver. Mount the existing data volume in the new container to keep the data: deleting the service deletes it.',
      }
    case 'not_provided_on_control_plane':
      return {
        title: 'Backups cannot reach overlay addresses',
        detail,
        remedy: null,
      }
    case 'ready':
    case 'disabled':
    case 'not_needed':
    case 'unknown':
      return null
  }
}
