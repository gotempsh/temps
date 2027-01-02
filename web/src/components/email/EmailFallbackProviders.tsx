// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  addFallbackProvider,
  orderFallbackProviders,
  removeFallbackProvider,
  verifyFallbackProvider,
  type EmailProviderResponse,
  type FallbackProviderResponse,
} from '@/api/client'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { Checkbox } from '@/components/ui/checkbox'
import { ConfirmDeleteDialog } from '@/components/ui/confirm-delete-dialog'
import {
  EmailProviderLogo,
  type EmailProviderType,
} from '@/components/ui/email-provider-logo'
import { EmptyState } from '@/components/ui/empty-state'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { useIsInstanceAdmin } from '@/hooks/useIsInstanceAdmin'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import { Button, Callout, Status, type StatusTone } from '@temps-sdk/ds'
import { ArrowDown, ArrowUp, Mail, Plus } from 'lucide-react'
import { useState } from 'react'
import { Link } from 'react-router'
import { toast } from 'sonner'
import { DnsRecordsTable } from './EmailDomainsManagement'
import { problemMessage } from './sharedUtils'
import {
  fallbackProvidersKey,
  useFallbackProviders,
} from './useFallbackProviders'

/** The most the server accepts for one domain. */
const MAX_FALLBACK_PROVIDERS = 3

function fallbackStatus(fallback: FallbackProviderResponse): {
  tone: StatusTone
  label: string
} {
  if (!fallback.provider_is_active) {
    return { tone: 'idle', label: 'Provider inactive' }
  }
  switch (fallback.status) {
    case 'verified':
      return { tone: 'ok', label: 'Ready' }
    case 'failed':
      return { tone: 'error', label: 'Failed' }
    default:
      return { tone: 'warn', label: 'Not sending yet' }
  }
}

/** The records to publish: the combined value where one name has to serve all. */
function toPublish(fallback: FallbackProviderResponse) {
  return fallback.dns_records.map((record) => ({
    ...record,
    value: record.combined_value ?? record.value,
  }))
}

function FallbackRow({
  fallback,
  position,
  last,
  busy,
  verifying,
  onMove,
  onVerify,
  onRemove,
}: {
  fallback: FallbackProviderResponse
  position: number
  last: boolean
  busy: boolean
  verifying: boolean
  onMove: (by: -1 | 1) => void
  onVerify: () => void
  onRemove: () => void
}) {
  const isAdmin = useIsInstanceAdmin()
  const verified = fallback.status === 'verified'
  const isSmtp = fallback.provider_type === 'smtp'
  const [showRecords, setShowRecords] = useState(!verified)
  const status = fallbackStatus(fallback)
  const name = fallback.provider_name

  return (
    <li className="space-y-3 py-3 first:pt-0">
      <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
        <span className="text-sm tabular-nums text-muted-foreground">
          {position + 1}
        </span>
        <EmailProviderLogo
          provider={fallback.provider_type as EmailProviderType}
          size={16}
        />
        <Link
          to={`/email/providers/${fallback.provider_id}`}
          className="min-w-0 flex-1 text-sm font-medium [overflow-wrap:anywhere] hover:underline"
        >
          {name}
        </Link>
        <Status tone={status.tone} label={status.label} />
        <div className="flex flex-wrap items-center gap-1">
          <Button
            variant="ghost"
            size="icon"
            aria-label={`Try ${name} earlier`}
            title="Try earlier"
            disabled={busy || position === 0}
            onClick={() => onMove(-1)}
          >
            <ArrowUp className="size-4" />
          </Button>
          <Button
            variant="ghost"
            size="icon"
            aria-label={`Try ${name} later`}
            title="Try later"
            disabled={busy || last}
            onClick={() => onMove(1)}
          >
            <ArrowDown className="size-4" />
          </Button>
          {(!isSmtp || (isAdmin && !verified)) && (
            <Button
              variant="outline"
              size="sm"
              onClick={onVerify}
              busy={verifying}
              busyLabel={isSmtp ? 'Enabling…' : 'Verifying…'}
            >
              {isSmtp ? 'Enable sending' : 'Verify DNS'}
            </Button>
          )}
          <Button
            variant="outline"
            size="sm"
            disabled={busy}
            onClick={onRemove}
          >
            Remove
          </Button>
        </div>
      </div>

      {isSmtp && !verified && (
        <p className="text-sm text-muted-foreground">
          {isAdmin
            ? 'Temps doesn’t check DNS for SMTP providers. Verify the domain there, then enable sending.'
            : 'Temps cannot tell who owns a domain on an SMTP provider, so an instance administrator enables sending.'}
        </p>
      )}
      {fallback.verification_error && (
        <p className="text-sm text-destructive [overflow-wrap:anywhere]">
          {fallback.verification_error}
        </p>
      )}

      {fallback.dns_records.length > 0 && (
        <>
          <Button
            variant="ghost"
            size="sm"
            aria-expanded={showRecords}
            onClick={() => setShowRecords((shown) => !shown)}
          >
            {showRecords ? 'Hide records' : 'Show records'}
          </Button>
          {showRecords && (
            <div className="space-y-3">
              {fallback.dns_records
                .filter((record) => record.note)
                .map((record) => (
                  <Callout
                    key={`${record.record_type} ${record.name}`}
                    tone="warning"
                    title={`${record.record_type} ${record.name}`}
                  >
                    {record.note}
                  </Callout>
                ))}
              <DnsRecordsTable records={toPublish(fallback)} />
            </div>
          )}
        </>
      )}
    </li>
  )
}

function AddFallback({
  available,
  adding,
  onAdd,
}: {
  available: EmailProviderResponse[]
  adding: boolean
  onAdd: (body: {
    provider_id: number
    existing: boolean
    provider_identity_id: string | null
  }) => void
}) {
  const [providerId, setProviderId] = useState<number>()
  const [existing, setExisting] = useState(false)
  const [identityId, setIdentityId] = useState('')
  const provider = available.find((found) => found.id === providerId)
  const needsIdentity = existing && provider?.provider_type === 'scaleway'
  // Registering and looking up are the same for an SMTP relay.
  const canExist = provider !== undefined && provider.provider_type !== 'smtp'

  return (
    <div className="space-y-3">
      <div className="flex flex-col gap-2 sm:flex-row">
        <Select
          value={provider ? String(provider.id) : ''}
          onValueChange={(value) => setProviderId(Number(value))}
        >
          <SelectTrigger
            className="w-full sm:w-[280px]"
            aria-label="Provider to fall back to"
          >
            <SelectValue placeholder="Select email provider" />
          </SelectTrigger>
          <SelectContent>
            {available.map((found) => (
              <SelectItem key={found.id} value={String(found.id)}>
                {found.name}
              </SelectItem>
            ))}
          </SelectContent>
        </Select>
        <Button
          disabled={!provider || (needsIdentity && !identityId.trim())}
          busy={adding}
          busyLabel="Adding…"
          onClick={() => {
            if (!provider) return
            onAdd({
              provider_id: provider.id,
              existing: canExist && existing,
              provider_identity_id: needsIdentity ? identityId.trim() : null,
            })
          }}
        >
          <Plus className="mr-2 size-4" />
          Add fallback
        </Button>
      </div>
      {canExist && (
        <div className="flex items-center gap-2">
          <Checkbox
            id="fallback-existing"
            checked={existing}
            onCheckedChange={(checked) => setExisting(checked === true)}
          />
          <Label htmlFor="fallback-existing" className="font-normal">
            The domain is already set up at {provider.name}
          </Label>
        </div>
      )}
      {needsIdentity && (
        <div className="space-y-2">
          <Label htmlFor="fallback-identity">Scaleway domain ID</Label>
          <Input
            id="fallback-identity"
            className="w-full sm:w-[380px]"
            placeholder="12345678-1234-1234-1234-123456789012"
            autoComplete="off"
            value={identityId}
            onChange={(event) => setIdentityId(event.target.value)}
          />
        </div>
      )}
    </div>
  )
}

/**
 * The providers that send a domain's email when its own refuses it. Shown
 * without any too: that is where an administrator finds out it exists.
 */
export function EmailFallbackProviders({
  domainId,
  domain,
  primary,
  providers,
}: {
  domainId: number
  domain: string
  /** The domain's own provider. */
  primary: EmailProviderResponse | undefined
  providers: EmailProviderResponse[]
}) {
  const queryClient = useQueryClient()
  const queryKey = fallbackProvidersKey(domainId)
  const [toRemove, setToRemove] = useState<FallbackProviderResponse | null>(
    null
  )
  const {
    data: fallbacks,
    isPending,
    error,
    refetch,
  } = useFallbackProviders(domainId)
  const refresh = () => queryClient.invalidateQueries({ queryKey })
  // Counts the providers added here: each gets a new form, and nothing else
  // empties the one being filled in.
  const [addedCount, setAddedCount] = useState(0)

  const add = useMutation({
    mutationFn: async (body: {
      provider_id: number
      existing: boolean
      provider_identity_id: string | null
    }) => {
      const response = await addFallbackProvider({
        path: { id: domainId },
        body,
      })
      if (response.error || !response.data) {
        throw new Error(
          problemMessage(response.error, 'Failed to add the provider')
        )
      }
      return response.data
    },
    onSuccess: (added) => {
      toast.success(`${added.provider_name} added`, {
        description:
          added.status === 'verified'
            ? undefined
            : 'It sends once the domain is verified there.',
      })
      setAddedCount((count) => count + 1)
      void refresh()
    },
    onError: (failure: Error) =>
      toast.error('Could not add the provider', {
        description: failure.message,
      }),
  })

  const order = useMutation({
    mutationFn: async (provider_ids: number[]) => {
      const response = await orderFallbackProviders({
        path: { id: domainId },
        body: { provider_ids },
      })
      if (response.error || !response.data) {
        throw new Error(
          problemMessage(response.error, 'Failed to change the order')
        )
      }
      return response.data
    },
    onSuccess: (ordered) => {
      queryClient.setQueryData(queryKey, ordered)
      // Asking again drops a list asked for before the change, which would
      // arrive after it with the order it had.
      void refresh()
    },
    onError: (failure: Error) => {
      toast.error('Could not change the order', {
        description: failure.message,
      })
      void refresh()
    },
  })

  const verify = useMutation({
    mutationFn: async (fallback: FallbackProviderResponse) => {
      const response = await verifyFallbackProvider({
        path: { id: domainId, provider_id: fallback.provider_id },
      })
      if (response.error || !response.data) {
        throw new Error(
          problemMessage(response.error, 'Failed to verify the domain')
        )
      }
      return response.data
    },
    onSuccess: (checked) => {
      if (checked.status === 'verified' && !checked.provider_is_active) {
        toast.warning(`${domain} is verified at ${checked.provider_name}`, {
          description: 'The provider is inactive, so it does not send yet.',
        })
      } else if (checked.status === 'verified') {
        toast.success(`${checked.provider_name} can send for ${domain}`)
      } else {
        toast.warning('Not verified yet', {
          description:
            checked.verification_error ??
            'DNS changes can take up to 48 hours to be seen.',
        })
      }
      void refresh()
    },
    onError: (failure: Error) =>
      toast.error('Could not verify the domain', {
        description: failure.message,
      }),
  })

  const remove = useMutation({
    mutationFn: async (fallback: FallbackProviderResponse) => {
      const response = await removeFallbackProvider({
        path: { id: domainId, provider_id: fallback.provider_id },
      })
      if (response.error) {
        throw new Error(
          problemMessage(response.error, 'Failed to remove the provider')
        )
      }
    },
    onSuccess: (_, fallback) => {
      toast.success(`${fallback.provider_name} removed`)
      setToRemove(null)
      void refresh()
    },
    onError: (failure: Error) =>
      toast.error('Could not remove the provider', {
        description: failure.message,
      }),
  })

  const move = (from: number, by: -1 | 1) => {
    const ids = (fallbacks ?? []).map((fallback) => fallback.provider_id)
    const [moved] = ids.splice(from, 1)
    ids.splice(from + by, 0, moved)
    order.mutate(ids)
  }

  const used = new Set([
    primary?.id,
    ...(fallbacks ?? []).map((fallback) => fallback.provider_id),
  ])
  const available = providers.filter(
    (provider) => provider.is_active && !used.has(provider.id)
  )
  const changing = order.isPending || remove.isPending
  const addProvider = (
    <Button variant="outline" size="sm" asChild>
      <Link to="/email/providers/new">
        <Plus className="mr-2 size-4" />
        Add provider
      </Link>
    </Button>
  )

  return (
    <Card>
      <CardHeader>
        <CardTitle>Fallback providers</CardTitle>
        <CardDescription>
          Tried in order when {primary?.name ?? 'the domain’s provider'} refuses
          an email.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        {error && (
          <Callout
            tone="error"
            title={
              fallbacks
                ? 'Couldn’t refresh fallback providers'
                : 'Couldn’t load fallback providers'
            }
          >
            <div className="flex items-center justify-between gap-3">
              <span>{error.message}</span>
              <Button
                variant="outline"
                size="sm"
                onClick={() => void refetch()}
              >
                Retry
              </Button>
            </div>
          </Callout>
        )}
        {isPending && <Skeleton className="h-14 w-full" />}
        {fallbacks && (
          <>
            {fallbacks.length > 0 ? (
              <ol className="divide-y">
                {fallbacks.map((fallback, index) => (
                  <FallbackRow
                    key={fallback.provider_id}
                    fallback={fallback}
                    position={index}
                    last={index === fallbacks.length - 1}
                    busy={changing}
                    verifying={
                      verify.isPending &&
                      verify.variables?.provider_id === fallback.provider_id
                    }
                    onMove={(by) => move(index, by)}
                    onVerify={() => verify.mutate(fallback)}
                    onRemove={() => setToRemove(fallback)}
                  />
                ))}
              </ol>
            ) : available.length > 0 ? (
              <EmptyState
                size="compact"
                icon={Mail}
                title="No fallback provider yet"
                description="An email this domain’s provider refuses is kept until you resend it."
              />
            ) : (
              <EmptyState
                size="compact"
                icon={Mail}
                title="No other active email provider is configured"
                description="Add one, for example SES in another region, to keep sending when this one refuses."
                action={addProvider}
              />
            )}
            {fallbacks.length < MAX_FALLBACK_PROVIDERS &&
              (available.length > 0 ? (
                <AddFallback
                  key={addedCount}
                  available={available}
                  adding={add.isPending}
                  onAdd={(body) => add.mutate(body)}
                />
              ) : (
                fallbacks.length > 0 && addProvider
              ))}
          </>
        )}
      </CardContent>

      <ConfirmDeleteDialog
        open={toRemove !== null}
        onOpenChange={(open) => {
          if (!open) setToRemove(null)
        }}
        resourceType="fallback provider"
        resourceName={toRemove?.provider_name ?? ''}
        verb="Remove"
        irreversible={false}
        consequences={`It no longer sends what the others refuse for ${domain}. An email it may already have sent is then not sent again by anyone. The domain stays registered at the provider.`}
        isPending={remove.isPending}
        onConfirm={() => {
          if (toRemove) remove.mutate(toRemove)
        }}
      />
    </Card>
  )
}
