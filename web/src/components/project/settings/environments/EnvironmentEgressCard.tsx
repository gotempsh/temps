// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { AlertTriangle, Clock, Loader2, Network } from 'lucide-react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { SettingsSection } from '@/components/ui/settings-section'
import { Skeleton } from '@/components/ui/skeleton'
import { ErrorAlert } from '@/components/utils/ErrorAlert'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { problemDetail } from '@/lib/api-problem'
import {
  allowedEgressDestinations,
  applyProfileChange,
  applyingRefetchInterval,
  egressDenyRules,
  egressProfileSummary,
  ENFORCEMENT_LIMITS,
  enforcementNotChecked,
  getEnvironmentNetworkPolicy,
  networkPolicyKeys,
  profileUpdate,
  setSubjectProfile,
  unenforcedRestrictionReason,
  type DefaultEnvironmentEgress,
  type EffectivePolicy,
} from '@/lib/network-policy'
import { cn } from '@/lib/utils'

const PROFILES: { value: DefaultEnvironmentEgress; title: string }[] = [
  { value: 'open', title: 'Open' },
  { value: 'restricted', title: 'Restricted' },
]

const SECTION_ID = 'setting-environment-outbound-access'
const TITLE = 'Outbound access'
const DESCRIPTION = 'What this environment may connect to.'

/**
 * The destinations a restricted environment still reaches. Deny rules are
 * checked before any allow, so when there are some they are listed too: an
 * allow entry is reachable only where no deny matches it.
 */
function AllowedDestinations({ policy }: { policy: EffectivePolicy }) {
  const destinations = allowedEgressDestinations(policy)
  const denies = egressDenyRules(policy)
  if (destinations.length === 0) {
    return (
      <p className="text-sm text-muted-foreground">
        Nothing is allowed yet: link a service to this project, or add a rule,
        to open a destination.
      </p>
    )
  }
  const allowList = (
    <ul
      aria-label="Allowed destinations"
      className="divide-y rounded-lg border text-sm"
    >
      {destinations.map((destination) => (
        <li
          key={destination.id}
          className="flex flex-wrap items-center gap-2 p-3"
        >
          <Badge variant="neutral-subtle">{destination.origin}</Badge>
          <span className="[overflow-wrap:anywhere]">{destination.text}</span>
          {destination.enforceable ? null : (
            <span className="text-muted-foreground">
              Not reachable through this rule: hostname rules need the egress
              proxy, which no node runs yet, so it opens nothing.
            </span>
          )}
        </li>
      ))}
    </ul>
  )
  if (denies.length === 0) return allowList
  return (
    <div className="space-y-2">
      <p className="text-sm text-muted-foreground">
        Allowed by these rules, except where a deny rule below also matches:
        deny rules are checked first.
      </p>
      {allowList}
      <ul
        aria-label="Blocked by deny rules"
        className="divide-y rounded-lg border text-sm"
      >
        {denies.map((deny) => (
          <li key={deny.id} className="flex flex-wrap items-center gap-2 p-3">
            <Badge variant="warning-subtle">deny</Badge>
            <span className="[overflow-wrap:anywhere]">{deny.text}</span>
            {deny.enforceable ? null : (
              <span className="text-muted-foreground">
                Not enforced: hostname rules need the egress proxy, which no
                node runs yet, so this destination is not blocked.
              </span>
            )}
          </li>
        ))}
      </ul>
    </div>
  )
}

/**
 * An environment's egress profile (ADR-052 §4): what it may reach, what that
 * blocks, and whether the node it runs on applies it. Anyone who can read the
 * environment sees it; switching it is for instance admins.
 */
export function EnvironmentEgressCard({
  projectId,
  environmentId,
}: {
  projectId: number
  environmentId: number
}) {
  const canEdit = useIsInstanceAdmin()
  const queryClient = useQueryClient()
  const queryKey = networkPolicyKeys.environment(projectId, environmentId)
  const policyQuery = useQuery({
    queryKey,
    queryFn: () => getEnvironmentNetworkPolicy(projectId, environmentId),
    refetchInterval: (query) =>
      applyingRefetchInterval(query.state.data?.enforcement),
    meta: { errorTitle: 'Could not load outbound access' },
  })
  const update = useMutation({
    mutationFn: (egress: DefaultEnvironmentEgress) => {
      const profile = policyQuery.data?.profile
      if (!profile) {
        return Promise.reject(new Error('Outbound access has not loaded yet.'))
      }
      return setSubjectProfile(
        'deployment',
        environmentId,
        profileUpdate(profile, 'egress', egress)
      )
    },
    meta: { errorTitle: 'Could not change outbound access' },
    onSuccess: (change) => {
      const previous = queryClient.getQueryData<EffectivePolicy>(queryKey)
      const next = previous ? applyProfileChange(previous, change) : undefined
      if (next) queryClient.setQueryData<EffectivePolicy>(queryKey, next)
      if (!change.enforcement) {
        toast.warning(`Outbound access set to ${change.egress}`, {
          description:
            'Saved, but whether the node it runs on enforces it could not be checked. This card shows it once it reloads.',
        })
        return
      }
      const reason = next
        ? unenforcedRestrictionReason({
            ...next,
            enforcement: change.enforcement,
          })
        : null
      if (reason && change.enforcement.applying) {
        toast.success(`Outbound access set to ${change.egress}`, {
          description:
            'The nodes it runs on are applying it. This card shows when they have.',
        })
      } else if (reason) {
        toast.warning(`Outbound access set to ${change.egress}, not enforced`, {
          description: reason,
        })
      } else {
        toast.success(`Outbound access set to ${change.egress}`)
      }
    },
    onError: (error) => {
      toast.error('Could not change outbound access', {
        description: problemDetail(error, 'The server refused the change.'),
      })
    },
    // Whatever the answer, the server may hold a change this card has not
    // seen (a failed request can still have been applied), so read it again.
    onSettled: () =>
      queryClient.invalidateQueries({ queryKey: networkPolicyKeys.all }),
  })

  if (policyQuery.isPending) {
    return (
      <SettingsSection
        id={SECTION_ID}
        title={TITLE}
        description={DESCRIPTION}
        icon={Network}
      >
        <div className="space-y-3" aria-busy="true">
          <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
            <Skeleton className="h-24 w-full" />
            <Skeleton className="h-24 w-full" />
          </div>
          <Skeleton className="h-4 w-2/3" />
        </div>
      </SettingsSection>
    )
  }

  if (!policyQuery.data) {
    return (
      <SettingsSection
        id={SECTION_ID}
        title={TITLE}
        description={DESCRIPTION}
        icon={Network}
      >
        <ErrorAlert
          title="Could not load outbound access"
          description={problemDetail(
            policyQuery.error,
            'The outbound access of this environment could not be loaded.'
          )}
          retry={() => policyQuery.refetch()}
          retrying={policyQuery.isFetching}
        />
      </SettingsSection>
    )
  }

  const policy = policyQuery.data
  const refreshFailure = policyQuery.isError ? (
    <ErrorAlert
      title="Could not reload outbound access"
      description={problemDetail(
        policyQuery.error,
        'Showing what was loaded before.'
      )}
      retry={() => policyQuery.refetch()}
      retrying={policyQuery.isFetching}
    />
  ) : null
  const egress = policy.profile.egress
  const notEnforced = unenforcedRestrictionReason(policy)
  const notChecked = enforcementNotChecked(policy.enforcement)
  const { applying, setup_path: setupPath } = policy.enforcement

  return (
    <SettingsSection
      id={SECTION_ID}
      title={TITLE}
      description={DESCRIPTION}
      icon={Network}
    >
      <div className="space-y-5">
        {refreshFailure}
        <div className="grid grid-cols-1 gap-3 md:grid-cols-2">
          {PROFILES.map((profile) => (
            <button
              key={profile.value}
              type="button"
              disabled={!canEdit || update.isPending}
              aria-pressed={egress === profile.value}
              onClick={() => {
                if (egress !== profile.value) update.mutate(profile.value)
              }}
              className={cn(
                'rounded-lg border p-4 text-left transition-colors enabled:hover:bg-muted/50 disabled:cursor-not-allowed',
                egress === profile.value
                  ? 'border-primary bg-primary/5'
                  : 'disabled:opacity-60'
              )}
            >
              <div className="flex items-center gap-2 font-medium">
                {profile.title}
                {update.isPending && update.variables === profile.value ? (
                  <Loader2 className="h-4 w-4 animate-spin text-muted-foreground" />
                ) : null}
              </div>
              <p className="mt-1 text-sm text-muted-foreground">
                {egressProfileSummary(profile.value)}
              </p>
            </button>
          ))}
        </div>

        <p className="text-sm" role="status">
          <span className="font-medium">
            Current profile: {egress}
            {policy.profile.egress_source === 'default'
              ? ' (the default for environments)'
              : ''}
            .
          </span>{' '}
          <span className="text-muted-foreground">
            {egressProfileSummary(egress)}
          </span>
        </p>

        {notChecked ? (
          <p className="text-sm text-muted-foreground" role="status">
            {policy.enforcement.reason}
          </p>
        ) : null}

        {notEnforced && applying ? (
          <Alert>
            <Clock className="h-4 w-4" />
            <AlertTitle>Being applied where this environment runs</AlertTitle>
            <AlertDescription>
              {notEnforced} Until then the policy from before the last change
              may still apply.
            </AlertDescription>
          </Alert>
        ) : notEnforced ? (
          <Alert variant="warning">
            <AlertTriangle className="h-4 w-4" />
            <AlertTitle>Not enforced where this environment runs</AlertTitle>
            <AlertDescription className="space-y-2">
              <p>{notEnforced}</p>
              <p>
                What is not filtered still reaches any address.{' '}
                {/* Withheld from who cannot open the page that fixes it. */}
                {setupPath ? (
                  <Link to={setupPath} className="font-medium underline">
                    Node modes
                  </Link>
                ) : null}
              </p>
            </AlertDescription>
          </Alert>
        ) : null}

        {egress === 'restricted' ? (
          <div className="space-y-2">
            <h3 className="text-sm font-medium">Still reachable</h3>
            <AllowedDestinations policy={policy} />
            <p className="text-sm text-muted-foreground">
              {ENFORCEMENT_LIMITS}
            </p>
          </div>
        ) : null}

        {canEdit ? (
          <p className="text-sm text-muted-foreground">
            <Link
              to={`/settings/network-policy?kind=deployment&id=${environmentId}`}
              className="underline"
            >
              Rules for this environment
            </Link>
          </p>
        ) : (
          <p className="text-sm text-muted-foreground">
            Read-only: only instance admins can change outbound access.
          </p>
        )}
      </div>
    </SettingsSection>
  )
}
