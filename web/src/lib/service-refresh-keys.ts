// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { QueryKey } from '@tanstack/react-query'

import {
  getClusterHealthQueryKey,
  getServiceQueryKey,
  listServiceProjectsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'

/**
 * The queries the service page's Refresh button refetches: everything the
 * header reads, the cluster health verdict ("No writable primary") among
 * them, so a recovered cluster stops reading as down at once.
 */
export function serviceRefreshQueryKeys(
  serviceId: number,
  routeId: string | undefined,
  backupsKey: QueryKey
): QueryKey[] {
  return [
    getServiceQueryKey({ path: { id: serviceId } }),
    listServiceProjectsQueryKey({ path: { id: serviceId } }),
    ['pg-upgrades', routeId],
    backupsKey,
    // The header badge and the health strip.
    ['service-health', serviceId],
    getClusterHealthQueryKey({ path: { id: serviceId } }),
  ]
}
