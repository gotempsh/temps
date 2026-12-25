// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// The project Domains page's addresses (ADR 064 D2, D3): per environment,
// each address once, with its audience, way in and state, the reason and
// the fix when it is not reachable, and, for a custom domain, what it does
// besides (redirect, tunnel) and its actions. A setup run is mentioned only
// while it needs attention (ADR 069 D5).

import { useQuery } from '@tanstack/react-query'
import { Link } from 'react-router'
import type {
  AddressReachability,
  CustomDomainResponse,
  EnvironmentResponse,
  ReachAction,
  ReachState,
} from '@/api/client'
import {
  getEnvironmentReachabilityOptions,
  getEnvironmentsOptions,
  listReachabilityRunsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import {
  AddressLink,
  CustomDomainNotes,
  CustomDomainRow,
  type DomainMenu,
} from '@/components/domains/CustomDomainParts'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Badge } from '@/components/ui/badge'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import { Skeleton } from '@/components/ui/skeleton'
import { problemDetail } from '@/lib/api-problem'
import { isLocalOnlyAddress, isOnServerComputer } from '@/lib/reach-summary'
import {
  addressAccessLabel,
  addressExtentLabel,
  insideExtent,
  insideUrl,
  isInternalAddress,
  isPrivateAudience,
} from '@/lib/reachability'
import {
  isEnvironmentSettled,
  isUnfinishedRun,
  PAGE_AUDIENCES,
  reachabilityPath,
  RUN_STATE_LABELS,
} from '@/lib/reachability-page'

const STATE_BADGES: Record<
  ReachState,
  {
    label: string
    variant:
      | 'success-subtle'
      | 'destructive-subtle'
      | 'warning-subtle'
      | 'neutral-subtle'
  }
> = {
  reachable: { label: 'Reachable', variant: 'success-subtle' },
  not_reachable: { label: 'Not reachable', variant: 'destructive-subtle' },
  checking: { label: 'Checking', variant: 'warning-subtle' },
  unknown: { label: 'Unknown', variant: 'neutral-subtle' },
}

/** It was open from the internet and is not any more, wherever else it opens. */
const LOST_INTERNET_BADGE = {
  label: 'Not reachable from the internet',
  variant: 'destructive-subtle',
} as const

/**
 * An address whose DNS answers only private addresses is internal, usually
 * on purpose: it is for clients on that network or VPN. When it is not this
 * server's own, Temps cannot check it from where it is. That is not
 * "Unknown".
 */
const INTERNAL_BADGE = {
  label: 'Private network',
  variant: 'neutral-subtle',
} as const

const isLocalOnly = (address: AddressReachability) =>
  address.state !== 'reachable' &&
  (isLocalOnlyAddress(address.address) ||
    insideExtent(address) === 'this_computer')

const failedInside = (address: AddressReachability) =>
  address.state !== 'reachable' && address.internal?.state === 'not_reachable'

/**
 * What an address's badges say. Reachable is said with how far it reaches,
 * and only after Temps opened it; that it was public and no longer is comes
 * first, whatever else still works.
 */
function addressBadges(address: AddressReachability) {
  const inside = insideExtent(address)
  const label = inside && addressExtentLabel(address)
  const usable = inside === 'network' || isOnServerComputer()
  const opens = label && {
    label,
    variant: usable ? ('success-subtle' as const) : ('neutral-subtle' as const),
  }
  if (address.lost_internet_at)
    return opens ? [LOST_INTERNET_BADGE, opens] : [LOST_INTERNET_BADGE]
  if (opens) return [opens]
  // Temps tried it on its own computer and it did not open there either.
  if (failedInside(address)) return [STATE_BADGES.not_reachable]
  // Only for the computer Temps runs on, and nobody was given another way
  // in: not a failure, nothing was set up yet.
  if (isLocalOnly(address))
    return [
      {
        label: isOnServerComputer() ? 'This computer only' : 'The server only',
        variant: 'neutral-subtle' as const,
      },
    ]
  if (isInternalAddress(address)) return [INTERNAL_BADGE]
  if (address.state === 'reachable' && isPrivateAudience(address.audience))
    return [
      {
        label: addressExtentLabel(address) ?? STATE_BADGES.reachable.label,
        variant: STATE_BADGES.reachable.variant,
      },
    ]
  return [STATE_BADGES[address.state]]
}

const LIST = 'divide-y rounded-lg border'

export function EnvironmentReachabilityList({
  projectId,
  projectSlug,
  domains: projectDomains,
  domainsPending = false,
  domainMenu,
  onAddDomain,
}: {
  projectId: number
  projectSlug: string
  /**
   * Opens the page's Add domain form, from an environment whose only
   * address opens on this computer.
   */
  /** Opens Add domain for the environment whose button was pressed. */
  onAddDomain?: (environmentId: number) => void
  /**
   * The project's custom domains, each shown on the address it is. Leave it
   * out while they are unknown (their request failed): every address then
   * stays, since none can be told to belong to a domain that moved.
   */
  domains?: CustomDomainResponse[]
  /** Whether the domains are still loading: not the same as having none. */
  domainsPending?: boolean
  domainMenu?: DomainMenu
}) {
  const environments = useQuery({
    ...getEnvironmentsOptions({ path: { project_id: projectId } }),
  })
  if (environments.isPending) return <Skeleton className="h-24 w-full" />
  // A failed refresh keeps the environments already shown, with the error
  // beside them; only a first load that failed shows the error alone.
  const loadError = environments.isError && (
    <Alert variant="destructive">
      <AlertDescription>
        {problemDetail(environments.error, 'Could not load the environments.')}{' '}
        <Button variant="link" onClick={() => environments.refetch()}>
          Retry
        </Button>
      </AlertDescription>
    </Alert>
  )
  const domains = projectDomains ?? []
  const list = environments.data ?? []
  const known = new Set(list.map((environment) => environment.id))
  const elsewhere = domains.filter(
    (domain) => !domain.environment || !known.has(domain.environment.id)
  )
  return (
    <div className="space-y-6">
      {loadError}
      {list.map((environment) => (
        <EnvironmentAddresses
          key={environment.id}
          projectId={projectId}
          projectSlug={projectSlug}
          environment={environment}
          domains={domains.filter(
            (domain) => domain.environment?.id === environment.id
          )}
          domainsKnown={projectDomains !== undefined}
          domainsPending={domainsPending}
          domainMenu={domainMenu}
          onAddDomain={onAddDomain}
        />
      ))}
      {elsewhere.length > 0 && (
        // Without the environments every domain is listed here, so its
        // actions stay at hand while they cannot be grouped.
        <section
          className="space-y-2"
          aria-label={environments.data ? 'Other domains' : 'Domains'}
        >
          <h3 className="text-sm font-medium">
            {environments.data ? 'Other domains' : 'Domains'}
          </h3>
          <ul className={LIST}>
            {elsewhere.map((domain) => (
              <CustomDomainRow
                key={domain.id}
                domain={domain}
                menu={domainMenu}
              />
            ))}
          </ul>
        </section>
      )}
    </div>
  )
}

function EnvironmentAddresses({
  projectId,
  projectSlug,
  environment,
  domains,
  domainsKnown,
  domainsPending,
  domainMenu,
  onAddDomain,
}: {
  projectId: number
  projectSlug: string
  environment: EnvironmentResponse
  domains: CustomDomainResponse[]
  /** Whether `domains` is this environment's full list, not a failed load. */
  domainsKnown: boolean
  domainsPending: boolean
  domainMenu?: DomainMenu
  /** Opens Add domain for the environment whose button was pressed. */
  onAddDomain?: (environmentId: number) => void
}) {
  const href = reachabilityPath(projectSlug, environment.id)
  const runs = useQuery({
    ...listReachabilityRunsOptions({
      path: { project_id: projectId, environment_id: environment.id },
    }),
    staleTime: 30_000,
    retry: false,
  })
  const newestRun = runs.data?.[0]
  const reachability = useQuery({
    ...getEnvironmentReachabilityOptions({
      path: { project_id: projectId, environment_id: environment.id },
    }),
    staleTime: 30_000,
    retry: false,
  })
  const byId = new Map(domains.map((domain) => [domain.id, domain]))
  // A check kept from before a failed refresh can still list a domain that
  // has since moved to another environment, gone, or been renamed; it shows
  // only as the domain it is now.
  const addresses = (reachability.data?.addresses ?? []).filter(
    (address) =>
      !domainsKnown ||
      address.custom_domain_id == null ||
      domainOf(address, byId) !== undefined
  )
  const settled =
    !reachability.isError && isEnvironmentSettled(addresses, newestRun?.state)
  const reachable = reachability.data?.state === 'reachable'
  // An internal address is not verified reachable, but it is an address the
  // environment already has: when nothing else needs fixing (every other
  // address opens on this computer only), its next step is a public one. A
  // public address that needs attention keeps "Make it reachable".
  const worksInside = (address: AddressReachability) =>
    !address.lost_internet_at &&
    (isInternalAddress(address) || insideExtent(address) === 'network')
  const internalOnly =
    !reachable &&
    addresses.some(worksInside) &&
    addresses.every(
      (address) =>
        worksInside(address) ||
        (isLocalOnly(address) && !address.lost_internet_at)
    )
  const shown = new Set(
    addresses.flatMap((address) => domainOf(address, byId)?.id ?? [])
  )
  // A domain the check has not answered for still appears, once.
  const unmatched = reachability.isPending
    ? []
    : domains.filter((domain) => !shown.has(domain.id))
  const runNeedsAttention =
    newestRun && newestRun.state !== 'succeeded' && newestRun.state !== 'undone'
  // No custom domain, and every address it has only opens on this computer:
  // the page says what it has, what is missing, and offers the next step.
  const onlyThisComputer =
    domainsKnown &&
    domains.length === 0 &&
    addresses.length > 0 &&
    addresses.every(isLocalOnly)
  const headingId = `environment-${environment.id}-addresses`
  return (
    <section className="space-y-2" aria-labelledby={headingId}>
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h3 id={headingId} className="text-sm font-medium">
          {environment.name}
        </h3>
        <Button
          size="sm"
          variant={
            settled
              ? 'ghost'
              : reachable || internalOnly
                ? 'outline'
                : 'default'
          }
          asChild
        >
          <Link
            to={
              internalOnly
                ? reachabilityPath(projectSlug, environment.id, {
                    audience: 'public',
                  })
                : href
            }
          >
            {reachable
              ? 'Make another address reachable'
              : internalOnly
                ? 'Add public address'
                : 'Make it reachable'}
          </Link>
        </Button>
      </div>
      {reachability.isError && (
        <Alert variant="destructive">
          <AlertDescription>
            {problemDetail(
              reachability.error,
              'Could not tell whether it is reachable.'
            )}{' '}
            <Button variant="link" onClick={() => reachability.refetch()}>
              Retry
            </Button>
          </AlertDescription>
        </Alert>
      )}
      {reachability.isPending ? (
        <div className={LIST}>
          <AddressRowSkeleton />
          <AddressRowSkeleton />
        </div>
      ) : addresses.length + unmatched.length > 0 ? (
        <ul className={LIST}>
          {addresses.map((address) => (
            <AddressRow
              key={address.address}
              address={address}
              domain={domainOf(address, byId)}
              domainMenu={domainMenu}
              makeReachableHref={reachabilityPath(projectSlug, environment.id, {
                address: address.address,
                audience: PAGE_AUDIENCES.find((a) => a === address.audience),
              })}
            />
          ))}
          {unmatched.map((domain) => (
            <CustomDomainRow
              key={domain.id}
              domain={domain}
              menu={domainMenu}
            />
          ))}
          {domainsPending && (
            <li aria-hidden="true">
              <AddressRowSkeleton />
            </li>
          )}
        </ul>
      ) : domainsPending ? (
        <div className={LIST}>
          <AddressRowSkeleton />
        </div>
      ) : (
        // Empty only when both are known: with the domains unknown, one the
        // check has not answered for yet could still be this environment's.
        domainsKnown &&
        !reachability.isError && (
          <p className="text-sm text-muted-foreground">
            No address yet. Make it reachable gives it one.
          </p>
        )
      )}
      {onlyThisComputer && (
        <div
          data-onboarding="domains"
          className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-dashed px-3 py-2.5 text-sm"
        >
          <p className="min-w-0 text-muted-foreground [overflow-wrap:anywhere]">
            {addresses[0].address}{' '}
            {isOnServerComputer()
              ? 'is for this computer only. No domain is set up for anyone else to get in.'
              : 'is for the computer Temps runs on, not for yours. Add a domain to open the app from here.'}
          </p>
          {onAddDomain && (
            <Button
              size="sm"
              variant="outline"
              onClick={() => onAddDomain(environment.id)}
            >
              Add domain
            </Button>
          )}
        </div>
      )}
      {runNeedsAttention && (
        <p className="text-sm text-muted-foreground">
          {isUnfinishedRun(newestRun.state) ? 'Setup in progress' : 'Setup'} for{' '}
          {newestRun.address ?? 'an address'}:{' '}
          {RUN_STATE_LABELS[newestRun.state]} ·{' '}
          <Link
            className="text-foreground underline underline-offset-4"
            to={reachabilityPath(projectSlug, environment.id, {
              run: newestRun.id,
            })}
          >
            Open it
          </Link>
        </p>
      )}
    </section>
  )
}

/** Hostnames compare without case or a trailing dot. */
function sameHost(a: string, b: string): boolean {
  const host = (name: string) => name.replace(/\.$/, '').toLowerCase()
  return host(a) === host(b)
}

/**
 * The domain an address is: the one it names, while the check still names
 * it by its current hostname. A check from before a rename names the old one.
 */
function domainOf(
  address: AddressReachability,
  byId: Map<number, CustomDomainResponse>
): CustomDomainResponse | undefined {
  if (address.custom_domain_id == null) return undefined
  const domain = byId.get(address.custom_domain_id)
  return domain && sameHost(domain.domain, address.address) ? domain : undefined
}

function AddressRowSkeleton() {
  return (
    <div className="flex items-center gap-2 px-3 py-2.5">
      <Skeleton className="h-4 w-48" />
      <Skeleton className="h-5 w-20" />
    </div>
  )
}

/**
 * What needs fixing on an address visitors can still open, such as a
 * certificate that expires within days and whose renewal failed.
 */
function addressWarnings(address: AddressReachability) {
  return (address.findings ?? []).filter(
    (finding) => finding.level === 'warning'
  )
}

function AddressRow({
  address,
  domain,
  domainMenu,
  makeReachableHref,
}: {
  address: AddressReachability
  domain?: CustomDomainResponse
  domainMenu?: DomainMenu
  makeReachableHref: string
}) {
  const inside = insideExtent(address)
  const internal =
    !address.lost_internet_at && (isInternalAddress(address) || !!inside)
  // What stops it on this server (the listener, the certificate) comes
  // before another way in, which would not fix it.
  const fix = failedInside(address) ? address.internal?.action : undefined
  return (
    <li className="flex items-start gap-3 px-3 py-2.5 text-sm">
      <div className="min-w-0 flex-1 space-y-1">
        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
          <AddressLink
            address={address.address}
            href={inside && insideUrl(address)}
            // From another computer the name leads to that computer.
            linked={isOnServerComputer() || !isLocalOnly(address)}
          />
          {addressBadges(address).map((badge) => (
            <Badge key={badge.label} variant={badge.variant}>
              {badge.label}
            </Badge>
          ))}
          <span className="text-xs text-muted-foreground">
            {addressAccessLabel(address)}
          </span>
        </div>
        {address.state !== 'reachable' && (
          <p className="text-muted-foreground">{address.reason}</p>
        )}
        {fix && (
          <AddressAction action={fix} makeReachableHref={makeReachableHref} />
        )}
        {address.action && address.state !== 'reachable' && (
          <AddressAction
            action={address.action}
            makeReachableHref={makeReachableHref}
            secondary={internal || !!fix}
          />
        )}
        {address.state === 'reachable' &&
          addressWarnings(address).map((warning) => (
            <div key={warning.kind} className="space-y-1">
              <p className="text-muted-foreground">{warning.message}</p>
              {warning.action && (
                <AddressAction
                  action={warning.action}
                  makeReachableHref={makeReachableHref}
                />
              )}
            </div>
          ))}
        {domain && <CustomDomainNotes domain={domain} />}
      </div>
      {domain && domainMenu?.(domain)}
    </li>
  )
}

function AddressAction({
  action,
  makeReachableHref,
  secondary = false,
}: {
  action: ReachAction
  makeReachableHref: string
  /**
   * For an address that works as it is (an internal one): making it public
   * is an option offered quietly, not the fix.
   */
  secondary?: boolean
}) {
  if (action.kind === 'make_reachable' && secondary)
    return (
      <Link
        className="text-xs text-muted-foreground underline underline-offset-4 hover:text-foreground"
        to={makeReachableHref}
        title="Give it a public address or tunnel so anyone on the internet can open it"
      >
        {action.label}
      </Link>
    )
  if (action.kind === 'make_reachable')
    return (
      <Button size="sm" variant="link" className="h-auto p-0" asChild>
        <Link to={makeReachableHref}>{action.label}</Link>
      </Button>
    )
  if (action.command)
    return (
      <div className="flex flex-wrap items-center gap-2 text-xs">
        <span className="text-muted-foreground">{action.label}</span>
        <code className="rounded bg-muted px-1.5 py-0.5">{action.command}</code>
        <CopyButton value={action.command} minimal />
      </div>
    )
  if (action.href)
    return (
      <Link className="text-xs underline" to={action.href}>
        {action.label}
      </Link>
    )
  return <p className="text-xs text-muted-foreground">{action.label}</p>
}
