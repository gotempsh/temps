// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * An allow-list proposed from what an environment was recorded connecting
 * to. Nothing is picked for the operator: they choose destinations and add
 * them as rules. Restricting egress stays a separate step.
 */
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { ListChecks, TriangleAlert } from 'lucide-react'
import { useState } from 'react'
import { toast } from 'sonner'
import type { EgressProposal, ProposedDestination } from '@/api/client'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { Checkbox } from '@/components/ui/checkbox'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'
import {
  allowDestinations,
  DEFAULT_WINDOW,
  destinationKey,
  destinationName,
  endpointOfKey,
  egressProposalKey,
  fetchEgressProposal,
  MAX_APPLIED,
  PROPOSAL_WINDOWS,
  toAllow,
  unavailableReason,
} from '@/lib/egress-proposal'
import { networkPolicyKeys } from '@/lib/network-policy'
import { isForbiddenRead } from '@/lib/read-failure'

function Warnings({ proposal }: { proposal: EgressProposal }) {
  if (proposal.warnings.length === 0) return null
  return (
    <ul className="space-y-1.5 rounded-lg border border-warning/40 bg-warning/5 p-3 text-sm">
      {proposal.warnings.map((warning) => (
        <li key={warning.code} className="flex items-start gap-2">
          <TriangleAlert
            className="mt-0.5 h-4 w-4 shrink-0 text-warning"
            aria-hidden
          />
          <span>{warning.message}</span>
        </li>
      ))}
    </ul>
  )
}

function DestinationRow({
  destination,
  picked,
  onPick,
}: {
  destination: ProposedDestination
  picked: boolean
  onPick: (picked: boolean) => void
}) {
  const reason = unavailableReason(destination)
  const name = destinationName(destination)
  const id = `egress-destination-${destinationKey(destination)}`
  return (
    <li className="flex flex-wrap items-start gap-x-3 gap-y-2 p-3">
      <Checkbox
        id={id}
        className="mt-0.5"
        checked={picked && reason === null}
        disabled={reason !== null}
        onCheckedChange={(value) => onPick(value === true)}
        aria-label={`Allow ${name} at ${destination.address ?? 'an unknown address'}`}
      />
      <label htmlFor={id} className="min-w-0 flex-1 space-y-0.5">
        <span className="block break-all text-sm font-medium">{name}</span>
        <span className="block break-all text-xs text-muted-foreground">
          {destination.address ?? 'no address'} ·{' '}
          {destination.connections.toLocaleString()} connection
          {destination.connections === 1 ? '' : 's'}
        </span>
      </label>
      <span className="flex w-full flex-wrap gap-1.5 pl-7 sm:w-auto sm:shrink-0 sm:justify-end sm:pl-0">
        {destination.host == null ? (
          <Badge variant="neutral-subtle">Address only</Badge>
        ) : null}
        {destination.host_addresses > 1 ? (
          <Badge variant="warning-subtle">
            {destination.host_addresses} addresses
          </Badge>
        ) : null}
        {reason === null ? null : (
          <Badge
            variant={
              destination.already_allowed ? 'success-subtle' : 'neutral-subtle'
            }
          >
            {reason}
          </Badge>
        )}
      </span>
    </li>
  )
}

export function EgressProposalCard({
  environmentId,
}: {
  environmentId: number
}) {
  const queryClient = useQueryClient()
  const [days, setDays] = useState<number>(DEFAULT_WINDOW)
  const [picked, setPicked] = useState<ReadonlySet<string>>(new Set())
  const query = useQuery({
    queryKey: egressProposalKey(environmentId, days),
    queryFn: ({ signal }) => fetchEgressProposal(environmentId, days, signal),
    meta: { errorTitle: 'Could not load the proposed allow-list' },
  })
  const apply = useMutation({
    mutationFn: (destinations: ReturnType<typeof toAllow>) =>
      allowDestinations(environmentId, destinations),
    meta: { errorTitle: 'Could not allow the destinations' },
    onSuccess: (result, sent) => {
      // What was picked while the request ran stays picked.
      const added = new Set(
        sent.map(({ address, port }) => `${address}|${port}`)
      )
      setPicked(
        (previous) =>
          new Set([...previous].filter((key) => !added.has(endpointOfKey(key))))
      )
      toast.success(
        `${result.created.length} rule${result.created.length === 1 ? '' : 's'} added`
      )
    },
    onError: (error) => {
      toast.error('Could not allow the destinations', {
        description: problemDetail(error, 'Check the rules and try again.'),
      })
    },
    // The proposal, the rules and the workload's policy changed, or may have
    // when the answer was lost.
    onSettled: () =>
      void queryClient.invalidateQueries({ queryKey: networkPolicyKeys.all }),
  })
  const destinations = query.data?.destinations ?? []
  const available = destinations.filter((d) => unavailableReason(d) === null)
  const chosen = toAllow(destinations, picked)
  const allPicked =
    available.length > 0 &&
    available.every((d) => picked.has(destinationKey(d)))

  return (
    <section
      aria-label="Recorded destinations"
      className="space-y-4 rounded-lg border bg-card p-4 text-card-foreground"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-2">
          <ListChecks className="h-4 w-4 text-muted-foreground" />
          <h2 className="text-base font-semibold">Recorded destinations</h2>
        </div>
        <Select
          value={String(days)}
          onValueChange={(value) => setDays(Number(value))}
        >
          <SelectTrigger className="w-[150px]" aria-label="Recorded in">
            <SelectValue />
          </SelectTrigger>
          <SelectContent>
            {PROPOSAL_WINDOWS.map((window) => (
              <SelectItem key={window} value={String(window)}>
                Last {window} days
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
      </div>
      {query.isPending ? (
        <div className="space-y-2" aria-busy="true">
          <Skeleton className="h-10 w-full" />
          <Skeleton className="h-10 w-full" />
          <Skeleton className="h-10 w-full" />
        </div>
      ) : null}
      {query.isError ? (
        <ReadFailure
          resource="Proposed allow-list"
          error={query.error}
          embedded
          onRetry={
            isForbiddenRead(query.error)
              ? undefined
              : () => void query.refetch()
          }
          retrying={query.isFetching}
        />
      ) : null}
      {query.data ? (
        <>
          <Warnings proposal={query.data} />
          {destinations.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              {query.data.recording
                ? 'No outbound connections recorded yet.'
                : 'Turn on outbound recording in the environment to list what it uses, for example api.example.com:443.'}
            </p>
          ) : (
            <>
              <ul className="max-h-96 divide-y overflow-y-auto rounded-lg border">
                {destinations.map((destination) => {
                  const key = destinationKey(destination)
                  return (
                    <DestinationRow
                      key={key}
                      destination={destination}
                      picked={picked.has(key)}
                      onPick={(value) =>
                        setPicked((previous) => {
                          const next = new Set(previous)
                          if (value) next.add(key)
                          else next.delete(key)
                          return next
                        })
                      }
                    />
                  )
                })}
              </ul>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <Button
                  variant="ghost"
                  size="sm"
                  disabled={available.length === 0}
                  onClick={() =>
                    setPicked(
                      allPicked
                        ? new Set()
                        : new Set(available.map(destinationKey))
                    )
                  }
                >
                  {allPicked ? 'Clear selection' : 'Select all'}
                </Button>
                <div className="flex items-center gap-3">
                  {chosen.length > MAX_APPLIED ? (
                    <span className="text-sm text-destructive">
                      Choose at most {MAX_APPLIED}
                    </span>
                  ) : null}
                  <Button
                    size="sm"
                    disabled={
                      chosen.length === 0 ||
                      chosen.length > MAX_APPLIED ||
                      apply.isPending
                    }
                    onClick={() => apply.mutate(chosen)}
                  >
                    Allow {chosen.length > 0 ? chosen.length : 'selected'}
                  </Button>
                </div>
              </div>
            </>
          )}
        </>
      ) : null}
    </section>
  )
}
