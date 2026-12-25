// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { ShieldCheck } from 'lucide-react'
import { getHostPolicyOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  HostPolicyMachineResponse,
  HostPolicyResponse,
} from '@/api/client/types.gen'
import { Badge } from '@/components/ui/badge'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Skeleton } from '@/components/ui/skeleton'
import { QueryErrorAlert } from '@/components/nodes/mesh-ui'
import {
  capabilityStatusText,
  everyMachineReported,
  hostPolicyIsEmpty,
} from '@/lib/host-policy'
import { NODE_LIST_REFRESH_MS } from '@/lib/node-list-refresh'
import { refetchUnlessRefused } from '@/lib/query-retry'

const EXAMPLE = `version = 1

[deny]
capabilities = ["container_exec"]
compose_exceptions = ["privileged", "docker_socket"]`

/**
 * What each machine's host policy file refuses (ADR-135). Read-only: the
 * file is edited on the machine and takes effect when Temps restarts there,
 * so a stolen administrator credential cannot lift it from here either.
 *
 * Read again as often as the node list above it: a worker that joins, or
 * restarts with another file, changes what this card must say.
 */
export function HostPolicyCard({
  refreshMs = NODE_LIST_REFRESH_MS,
}: {
  /** How often to read the policy again; the node list's cadence. */
  refreshMs?: number
}) {
  const query = useQuery({
    ...getHostPolicyOptions(),
    // A refused read (a role without settings:read) is not asked again.
    refetchInterval: refetchUnlessRefused(refreshMs),
  })

  return (
    <Card id="host-policy" className="scroll-mt-20">
      <CardHeader>
        <CardTitle className="flex items-center gap-2">
          <ShieldCheck className="h-4 w-4" />
          Host policy
        </CardTitle>
        <CardDescription>
          What each machine refuses whatever the API is asked.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {query.isPending && (
          <div className="space-y-2">
            <Skeleton className="h-5 w-64" />
            <Skeleton className="h-16 w-full" />
          </div>
        )}
        {query.isError && (
          <QueryErrorAlert
            title="Could not load the host policy"
            error={query.error}
            onRetry={() => void query.refetch()}
            retrying={query.isFetching}
          />
        )}
        {query.data &&
          (hostPolicyIsEmpty(query.data) ? (
            <HostPolicyOnboarding
              instructions={query.data.change_instructions}
            />
          ) : (
            <HostPolicyDetails policy={query.data} />
          ))}
      </CardContent>
    </Card>
  )
}

function HostPolicyOnboarding({ instructions }: { instructions: string }) {
  return (
    <div className="space-y-2 text-sm">
      <p>
        No host policy refuses anything on any machine, so nothing is refused
        beyond permissions. To make a machine refuse terminal access and
        privileged Compose services even to an administrator, create or edit{' '}
        <span className="font-mono">/etc/temps/host-policy.toml</span> there:
      </p>
      <pre className="whitespace-pre-wrap rounded border bg-muted/40 p-2 font-mono text-xs [overflow-wrap:anywhere]">
        {EXAMPLE}
      </pre>
      <p className="text-muted-foreground">{instructions}</p>
    </div>
  )
}

function HostPolicyDetails({ policy }: { policy: HostPolicyResponse }) {
  const allReported = everyMachineReported(policy)
  return (
    <div className="space-y-4">
      <ul className="space-y-2 text-sm">
        {policy.capabilities.map((capability) => (
          <li
            key={capability.name}
            className="flex flex-col gap-1 sm:flex-row sm:items-start sm:justify-between"
          >
            <span className="min-w-0">
              <span className="font-medium">{capability.label}</span>
              <span className="block text-xs text-muted-foreground">
                Refuses {capability.refuses}
              </span>
            </span>
            <span
              className={`text-xs [overflow-wrap:anywhere] ${capability.nodes.length > 0 ? 'text-amber-700 dark:text-amber-400' : 'text-muted-foreground'}`}
            >
              {capabilityStatusText(capability, allReported)}
            </span>
          </li>
        ))}
      </ul>
      <div className="space-y-2">
        <h4 className="text-sm font-medium">Machines</h4>
        <ul className="space-y-2">
          {[policy.control_plane, ...policy.nodes].map((machine) => (
            <MachineRow
              key={machine.node_id ?? 'control-plane'}
              machine={machine}
            />
          ))}
        </ul>
      </div>
      <p className="text-xs text-muted-foreground">
        {policy.change_instructions}
      </p>
    </div>
  )
}

function MachineRow({ machine }: { machine: HostPolicyMachineResponse }) {
  const restricted =
    machine.denied_capabilities.length > 0 ||
    machine.pinned_compose_checks.length > 0
  return (
    <li className="space-y-1 rounded border p-2 text-sm">
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-mono [overflow-wrap:anywhere]">
          {machine.node}
        </span>
        {!machine.reported ? (
          <Badge variant="outline">Not reported</Badge>
        ) : !restricted ? (
          <Badge variant="secondary">No restrictions</Badge>
        ) : null}
      </div>
      {!machine.reported && (
        <p className="text-xs text-muted-foreground">
          Its agent does not report a host policy. Upgrade it to see what it
          refuses.
        </p>
      )}
      {machine.denied_capabilities.length > 0 && (
        <p className="text-xs">
          Denies{' '}
          <span className="font-mono">
            {machine.denied_capabilities.join(', ')}
          </span>
        </p>
      )}
      {machine.pinned_compose_checks.length > 0 && (
        <p className="text-xs">
          Pins Compose checks{' '}
          <span className="font-mono [overflow-wrap:anywhere]">
            {machine.pinned_compose_checks.join(', ')}
          </span>
        </p>
      )}
    </li>
  )
}
