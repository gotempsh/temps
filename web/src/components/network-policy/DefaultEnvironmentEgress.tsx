// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertTriangle, Loader2 } from 'lucide-react'
import { toast } from 'sonner'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { ReadFailure } from '@/components/ui/read-failure'
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'
import {
  egressProfileSummary,
  getNetworkPolicySettings,
  networkPolicyKeys,
  updateNetworkPolicySettings,
  type DefaultEnvironmentEgress as DefaultEgress,
  type NetworkPolicySettings,
} from '@/lib/network-policy'
import { isForbiddenRead } from '@/lib/read-failure'
import { cn } from '@/lib/utils'

const OPTIONS: { value: DefaultEgress; title: string }[] = [
  { value: 'open', title: 'Open' },
  { value: 'restricted', title: 'Restricted' },
]

/**
 * Why a restricted default would not hold yet, or `null`: the server's
 * reason when some node a new environment can land on does not enforce.
 */
export function restrictedDefaultNotEnforcedReason(
  settings: Pick<
    NetworkPolicySettings,
    'default_environment_egress' | 'enforcement'
  >
): string | null {
  if (settings.default_environment_egress !== 'restricted') return null
  if (settings.enforcement.configured) return null
  return (
    settings.enforcement.reason ??
    'Not every node is in Enforce mode, so a new environment can land where its profile is not applied.'
  )
}

/**
 * The egress profile a newly created environment starts with. Existing
 * environments keep theirs and are switched on their own settings page.
 */
export function DefaultEnvironmentEgress({ canEdit }: { canEdit: boolean }) {
  const queryClient = useQueryClient()
  const query = useQuery({
    queryKey: networkPolicyKeys.settings,
    queryFn: getNetworkPolicySettings,
    meta: { errorTitle: 'Could not load the network policy settings' },
  })
  const update = useMutation({
    mutationFn: updateNetworkPolicySettings,
    meta: { errorTitle: 'Could not change the default' },
    onSuccess: (settings) => {
      queryClient.setQueryData(networkPolicyKeys.settings, settings)
      const reason = restrictedDefaultNotEnforcedReason(settings)
      const message = `New environments start ${settings.default_environment_egress}`
      if (reason) {
        toast.warning(`${message}, not enforced everywhere`, {
          description: reason,
        })
      } else {
        toast.success(message)
      }
    },
    onError: (error) => {
      toast.error('Could not change the default', {
        description: problemDetail(error, 'The server refused the change.'),
      })
    },
  })

  return (
    <section
      aria-labelledby="np-new-environments"
      className="space-y-3 rounded-lg border bg-card p-4 text-card-foreground"
    >
      <h2 id="np-new-environments" className="text-base font-semibold">
        New environments
      </h2>
      <p className="text-sm text-muted-foreground">
        The outbound access an environment is created with. Existing
        environments keep theirs; switch one in its settings.
      </p>
      {query.isPending ? (
        <div className="grid grid-cols-1 gap-3 md:grid-cols-2" aria-busy="true">
          <Skeleton className="h-20 w-full" />
          <Skeleton className="h-20 w-full" />
        </div>
      ) : query.isError ? (
        <ReadFailure
          resource="Network policy settings"
          error={query.error}
          embedded
          onRetry={
            isForbiddenRead(query.error)
              ? undefined
              : () => void query.refetch()
          }
          retrying={query.isFetching}
        />
      ) : (
        <DefaultEgressOptions
          settings={query.data}
          canEdit={canEdit}
          pending={update.isPending ? update.variables : undefined}
          onSelect={(value) => update.mutate(value)}
        />
      )}
    </section>
  )
}

function DefaultEgressOptions({
  settings,
  canEdit,
  pending,
  onSelect,
}: {
  settings: NetworkPolicySettings
  canEdit: boolean
  pending: DefaultEgress | undefined
  onSelect: (value: DefaultEgress) => void
}) {
  const current = settings.default_environment_egress
  const notEnforced = restrictedDefaultNotEnforcedReason(settings)
  return (
    <div className="space-y-3">
      <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
        {OPTIONS.map((option) => (
          <button
            key={option.value}
            type="button"
            disabled={!canEdit || pending !== undefined}
            aria-pressed={current === option.value}
            onClick={() => {
              if (current !== option.value) onSelect(option.value)
            }}
            className={cn(
              'rounded-lg border p-4 text-left transition-colors enabled:hover:bg-muted/50 disabled:cursor-not-allowed',
              current === option.value
                ? 'border-primary bg-primary/5'
                : 'disabled:opacity-60'
            )}
          >
            <div className="flex items-center gap-2 font-medium">
              {option.title}
              {pending === option.value ? (
                <Loader2 className="h-4 w-4 animate-spin text-muted-foreground" />
              ) : null}
            </div>
            <p className="mt-1 text-sm text-muted-foreground">
              {egressProfileSummary(option.value)}
            </p>
          </button>
        ))}
      </div>
      {notEnforced ? (
        <Alert variant="warning">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>Not enforced on every node</AlertTitle>
          <AlertDescription>{notEnforced}</AlertDescription>
        </Alert>
      ) : null}
      {canEdit ? null : (
        <p className="text-sm text-muted-foreground">
          Read-only: only instance admins can change the default.
        </p>
      )}
    </div>
  )
}
