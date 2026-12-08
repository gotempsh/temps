// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { adminListNodesOptions } from '@/api/client/@tanstack/react-query.gen'
import type { NodeInfoResponse } from '@/api/client/types.gen'
import { useNodeCapability } from '@/hooks/useNodeCapability'
import {
  standalonePlacement,
  type WorkerListLoad,
} from '@/lib/service-placement'
import { useQuery } from '@tanstack/react-query'
import { useMemo, useState } from 'react'

/** Active workers a standalone service can be placed on. */
export function activeWorkers(
  nodes: readonly NodeInfoResponse[] | undefined
): NodeInfoResponse[] {
  return (nodes ?? []).filter(
    (node) => node.status === 'active' && node.role === 'worker'
  )
}

/**
 * The machine a new standalone service runs on, with the same rules as the
 * full create page (`standalonePlacement`): a control plane that runs no
 * workloads is never offered, and the first active worker is chosen for it.
 */
export function useServicePlacement() {
  const [chosen, setChosen] = useState<string | null>(null)
  const nodes = useQuery({
    ...adminListNodesOptions(),
    retry: false,
  })
  const nodesResponse = nodes.data
  const workers = useMemo(
    () => activeWorkers(nodesResponse?.nodes),
    [nodesResponse]
  )
  const capability = useNodeCapability()
  const placement = useMemo(
    () =>
      standalonePlacement(
        chosen,
        capability.data?.local_workloads,
        workers.map((node) => node.id)
      ),
    [chosen, capability.data?.local_workloads, workers]
  )
  // A list already loaded stays usable while a refetch fails.
  const workersLoad: WorkerListLoad = nodesResponse
    ? 'loaded'
    : nodes.isError
      ? 'error'
      : 'pending'
  return {
    placement,
    workers,
    workersLoad,
    retryWorkers: () => void nodes.refetch(),
    retryingWorkers: nodes.isFetching,
    choose: setChosen,
  }
}
