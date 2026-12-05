// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Callout } from '@temps-sdk/ds'
import { getServiceClusterDnsOptions } from '@/api/client/@tanstack/react-query.gen'
import { Skeleton } from '@/components/ui/skeleton'
import { cn } from '@/lib/utils'
import { clusterDnsWarning } from './cluster-dns-warning'

/**
 * Warns when the service's container cannot resolve overlay addresses
 * (`*.temps.local`), so its backups cannot reach an object store on another
 * node. Renders nothing when there is nothing to fix. Changes nothing: the
 * operator decides when to recreate the container.
 */
export function ServiceClusterDnsWarning({
  serviceId,
  enabled = true,
  className,
}: {
  serviceId: number
  /** Read only while shown (a dialog passes its `open`). */
  enabled?: boolean
  className?: string
}) {
  const query = useQuery({
    ...getServiceClusterDnsOptions({ path: { id: serviceId } }),
    enabled,
    staleTime: 60_000,
  })

  if (enabled && query.isPending) {
    return <Skeleton className={cn('h-16 w-full rounded-md', className)} />
  }
  const warning = clusterDnsWarning(query.data)
  if (!warning) return null
  return (
    <Callout tone="warning" title={warning.title} className={className}>
      <p className="[overflow-wrap:anywhere]">{warning.detail}</p>
      {warning.remedy ? (
        <p className="mt-1 font-medium text-foreground">{warning.remedy}</p>
      ) : null}
    </Callout>
  )
}
