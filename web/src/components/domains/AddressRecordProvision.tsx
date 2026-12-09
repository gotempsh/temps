// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { Link } from 'react-router'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2, Wand2 } from 'lucide-react'
import { toast } from 'sonner'
import type { AddressRecordPlan } from '@/api/client'
import {
  createAddressRecordMutation,
  getAddressRecordPlanOptions,
  getAddressRecordPlanQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { Button } from '@/components/ui/button'
import { Label } from '@/components/ui/label'
import { Skeleton } from '@/components/ui/skeleton'
import { Switch } from '@/components/ui/switch'
import { problemDetail } from '@/lib/api-problem'
import { isRoleRefusal } from '@/lib/read-failure'

const DNS_PROVIDERS_PATH = '/dns-providers'

/**
 * "Create this A record with <provider>" on the HTTP-01 challenge: the
 * address record the challenge needs, written by the DNS provider that
 * manages the domain's zone. Never hidden: without a provider, a zone, the
 * scope or the permission, it says which, and where to fix it.
 */
export function AddressRecordProvision({
  domainId,
  canManage,
  onCreated,
}: {
  domainId: number
  /** The user may write domains and DNS records. */
  canManage: boolean
  onCreated?: () => void
}) {
  const queryClient = useQueryClient()
  const plan = useQuery({
    ...getAddressRecordPlanOptions({ path: { domain_id: domainId } }),
    retry: false,
  })
  // The choice belongs to the provider and zone it was made for: when a
  // refresh names another one, or this one stops proxying, it falls back
  // to DNS only instead of sending a stale "proxied".
  const target = proxyTarget(plan.data)
  const [choice, setChoice] = useState<{ target: string; proxied: boolean }>()
  const proxied =
    target !== null && choice?.target === target ? choice.proxied : false
  const setProxied = (value: boolean) => {
    if (target !== null) setChoice({ target, proxied: value })
  }
  const create = useMutation({
    ...createAddressRecordMutation(),
    meta: { errorTitle: 'Failed to create the DNS record' },
    onSuccess: async (record) => {
      toast.success(
        `Created ${record.record_type} ${record.name} → ${record.value} with ${record.provider.name}`
      )
      await queryClient.invalidateQueries({
        queryKey: getAddressRecordPlanQueryKey({
          path: { domain_id: domainId },
        }),
      })
      onCreated?.()
    },
  })

  return (
    <div className="flex flex-col gap-3 rounded-md bg-muted/40 p-4 sm:flex-row sm:items-start">
      <div className="flex flex-1 items-start gap-3">
        <div className="shrink-0 rounded-md bg-primary/10 p-2">
          <Wand2 className="size-4 text-primary" />
        </div>
        <div className="min-w-0 space-y-1">
          <p className="text-sm font-medium [overflow-wrap:anywhere]">
            {headline(plan.data)}
          </p>
          <PlanStatus
            plan={plan.data}
            loading={plan.isLoading}
            error={plan.error}
            retrying={plan.isFetching}
            onRetry={() => plan.refetch()}
            canManage={canManage}
          />
          {plan.data?.availability === 'ready' && (
            <ProxyChoice
              plan={plan.data}
              proxied={proxied}
              onChange={setProxied}
              disabled={!canManage || create.isPending}
            />
          )}
          {create.isError && (
            <p
              role="alert"
              className="text-sm text-destructive [overflow-wrap:anywhere]"
            >
              {createFailure(create.error)}
            </p>
          )}
          {create.isSuccess && (
            <p className="text-sm text-green-700 dark:text-green-400 [overflow-wrap:anywhere]">
              Created {create.data.record_type} {create.data.name} →{' '}
              {create.data.value}
              {create.data.proxied ? ' (proxied)' : ''}. Verify once it
              resolves.
            </p>
          )}
        </div>
      </div>
      {plan.data?.availability === 'ready' && (
        <Button
          size="sm"
          variant="outline"
          className="sm:shrink-0"
          title={`Create this ${plan.data.record_type} record with ${plan.data.provider?.name ?? 'the DNS provider'}`}
          disabled={!canManage || create.isPending}
          onClick={() =>
            create.mutate({
              path: { domain_id: domainId },
              body: { proxied },
            })
          }
        >
          {create.isPending ? (
            <>
              <Loader2 className="mr-2 size-4 animate-spin" />
              Creating…
            </>
          ) : (
            <>
              <Wand2 className="mr-2 size-4" />
              Create record
            </>
          )}
        </Button>
      )}
    </div>
  )
}

/** Who would proxy the record, or `null` when proxying is not offered. */
function proxyTarget(plan: AddressRecordPlan | undefined): string | null {
  if (plan?.availability !== 'ready' || !plan.proxy.supported) return null
  return `${plan.provider?.id ?? ''}:${plan.zone ?? ''}`
}

function createFailure(error: unknown): string {
  if (isRoleRefusal(error)) {
    return 'You don’t have permission to create DNS records here: it takes write access to domains and to DNS providers.'
  }
  return problemDetail(error, 'The DNS record was not created.')
}

function headline(plan: AddressRecordPlan | undefined): string {
  if (plan?.availability === 'ready' && plan.provider) {
    return `Create this ${plan.record_type} record with ${plan.provider.name}`
  }
  return `Create the ${plan?.record_type ?? 'A'} record with a DNS provider`
}

function PlanStatus({
  plan,
  loading,
  error,
  retrying,
  onRetry,
  canManage,
}: {
  plan: AddressRecordPlan | undefined
  loading: boolean
  error: unknown
  retrying: boolean
  onRetry: () => void
  canManage: boolean
}) {
  if (loading) {
    return (
      <Skeleton
        role="status"
        aria-label="Checking DNS providers"
        className="h-4 w-full sm:w-64"
      />
    )
  }
  if (error && isRoleRefusal(error)) {
    return (
      <p className="text-sm text-muted-foreground">
        You don&apos;t have permission to use DNS providers. Ask an admin for
        DNS provider access, or add the record above at your DNS host.
      </p>
    )
  }
  if (error || !plan) {
    return (
      <div className="space-y-2">
        <p role="alert" className="text-sm text-destructive">
          Could not check DNS providers:{' '}
          {problemDetail(error, 'the request failed')}
        </p>
        <Button
          size="sm"
          variant="outline"
          aria-disabled={retrying}
          onClick={() => {
            if (!retrying) onRetry()
          }}
        >
          {retrying ? 'Retrying…' : 'Retry'}
        </Button>
      </div>
    )
  }

  switch (plan.availability) {
    case 'ready':
      return (
        <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
          {canManage
            ? `In zone ${plan.zone}, pointing at ${plan.value}.`
            : 'You need write access to domains and DNS providers to create it.'}
        </p>
      )
    case 'no_provider':
      return (
        <SetupHint
          text="No DNS provider is configured. Add one to create this record automatically, or add it at your DNS host."
          href={plan.setup_path ?? DNS_PROVIDERS_PATH}
          label="Add DNS provider"
        />
      )
    case 'no_zone':
      return (
        <SetupHint
          text={plan.reason ?? 'No DNS provider manages this zone.'}
          href={plan.setup_path ?? DNS_PROVIDERS_PATH}
          label="DNS providers"
        />
      )
    case 'outside_scope':
      return (
        <SetupHint
          text={`${plan.reason ?? 'This name is outside the provider’s record scope.'} Add the record above at your DNS host instead.`}
          href={plan.setup_path ?? DNS_PROVIDERS_PATH}
          label="Provider settings"
        />
      )
    case 'provider_cannot_write':
      return (
        <SetupHint
          text={
            plan.reason ??
            'The DNS provider for this zone cannot write a single record. Add the record above at your DNS host.'
          }
          href={plan.setup_path ?? DNS_PROVIDERS_PATH}
          label="DNS providers"
        />
      )
    case 'no_public_address':
    case 'wildcard':
      return (
        <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
          {plan.reason}
        </p>
      )
  }
}

function SetupHint({
  text,
  href,
  label,
}: {
  text: string
  href: string
  label: string
}) {
  return (
    <div className="space-y-2">
      <p className="text-sm text-muted-foreground [overflow-wrap:anywhere]">
        {text}
      </p>
      <Button size="sm" variant="outline" asChild>
        <Link to={href}>{label}</Link>
      </Button>
    </div>
  )
}

function ProxyChoice({
  plan,
  proxied,
  onChange,
  disabled,
}: {
  plan: AddressRecordPlan
  proxied: boolean
  onChange: (value: boolean) => void
  disabled: boolean
}) {
  if (!plan.proxy.supported) {
    return plan.proxy.note ? (
      <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
        DNS only: {plan.proxy.note}
      </p>
    ) : null
  }
  return (
    <div className="space-y-1 pt-1">
      <div className="flex items-center gap-2">
        <Switch
          id={`address-record-proxied-${plan.domain_id}`}
          checked={proxied}
          onCheckedChange={onChange}
          disabled={disabled}
        />
        <Label
          htmlFor={`address-record-proxied-${plan.domain_id}`}
          className="text-sm font-normal"
        >
          Proxied through {plan.provider?.name ?? 'the provider'}
        </Label>
      </div>
      {plan.proxy.note && (
        <p className="text-xs text-muted-foreground [overflow-wrap:anywhere]">
          {plan.proxy.note}
        </p>
      )}
    </div>
  )
}
