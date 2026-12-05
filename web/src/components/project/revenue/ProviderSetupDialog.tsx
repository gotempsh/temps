// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Loader2 } from 'lucide-react'
import { type ReactNode, useState } from 'react'
import { useForm } from 'react-hook-form'
import { Link } from 'react-router'
import { z } from 'zod'
import {
  revenueCreateIntegrationMutation,
  revenueListIntegrationsQueryKey,
  revenueListProvidersOptions,
  revenueUpdateSecretMutation,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  IntegrationResponse,
  ProviderDescriptor,
} from '@/api/client/types.gen'
import { PublicCallbackUrl } from '@/components/settings/PublicCallbackUrl'
import { Button } from '@/components/ui/button'
import { CopyButton } from '@/components/ui/copy-button'
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from '@/components/ui/dialog'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { Skeleton } from '@/components/ui/skeleton'
import { usePublicIngress } from '@/hooks/usePublicIngress'
import { isInternalConsolePath } from '@/lib/cloud-telemetry-activation'
import { httpStatusOf } from '@/lib/http-error-status'
import { getErrorMessage } from '@/utils/errorHandling'
import { providerGuide } from './provider-guides'
import { revenueWebhookPath } from './webhook-path'

/**
 * Connects a payment provider in the order the provider imposes: it issues a
 * signing secret only for an endpoint whose URL it already has, so the
 * integration (and its URL) comes first and the secret is added to it.
 *
 * The integration exists from the first step on. Closing the dialog leaves it
 * listed as waiting for its secret, and opening it again with `integration`
 * continues from there.
 */
export function ProviderSetupDialog({
  projectId,
  open,
  onOpenChange,
  integration,
  integrations,
}: {
  projectId: number
  open: boolean
  onOpenChange: (open: boolean) => void
  /** The waiting integration to finish, or `null` to connect a new provider. */
  integration: IntegrationResponse | null
  /** The project's integrations as last read. */
  integrations: IntegrationResponse[]
}) {
  const providersQuery = useQuery({
    ...revenueListProvidersOptions(),
    enabled: open,
  })
  const [saved, setSaved] = useState<IntegrationResponse | null>(integration)

  // The list is newer than what this dialog was opened with or received, e.g.
  // when the URL was rotated from another tab.
  const current =
    integrations.find((i) => i.id === saved?.id && !saved.has_secret) ?? saved
  const descriptor = providersQuery.data?.find(
    (p) => p.name === current?.provider
  )
  const displayName = descriptor?.display_name ?? current?.provider ?? ''
  const close = () => onOpenChange(false)

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent className="max-h-[92dvh] max-w-lg grid-cols-[minmax(0,1fr)] overflow-y-auto">
        {current === null ? (
          <ChooseProviderStep
            projectId={projectId}
            providers={(providersQuery.data ?? []).filter(
              (p) => !integrations.some((i) => i.provider === p.name)
            )}
            loading={providersQuery.isPending}
            error={providersQuery.error}
            onRetry={() => void providersQuery.refetch()}
            onCreated={setSaved}
            onClose={close}
          />
        ) : current.has_secret ? (
          <ConnectedStep displayName={displayName} onClose={close} />
        ) : (
          <RegisterWebhookStep
            projectId={projectId}
            integration={current}
            displayName={displayName}
            events={descriptor?.recommended_events}
            eventsError={providersQuery.error}
            onRetryEvents={() => void providersQuery.refetch()}
            onSaved={setSaved}
            onClose={close}
          />
        )}
      </DialogContent>
    </Dialog>
  )
}

/** Keeps the project's integration list in step with a write's response. */
function useStoreIntegration(projectId: number) {
  const queryClient = useQueryClient()
  const queryKey = revenueListIntegrationsQueryKey({
    path: { project_id: projectId },
  })
  return {
    store: (integration: IntegrationResponse) => {
      queryClient.setQueryData<IntegrationResponse[]>(queryKey, (list) =>
        list === undefined
          ? list
          : [integration, ...list.filter((i) => i.id !== integration.id)]
      )
      void queryClient.invalidateQueries({ queryKey })
    },
    refresh: () => void queryClient.invalidateQueries({ queryKey }),
  }
}

function ChooseProviderStep({
  projectId,
  providers,
  loading,
  error,
  onRetry,
  onCreated,
  onClose,
}: {
  projectId: number
  providers: ProviderDescriptor[]
  loading: boolean
  error: unknown
  onRetry: () => void
  onCreated: (integration: IntegrationResponse) => void
  onClose: () => void
}) {
  const { store, refresh } = useStoreIntegration(projectId)
  const [choice, setChoice] = useState('')
  const provider = choice || providers[0]?.name || ''

  const create = useMutation({
    ...revenueCreateIntegrationMutation(),
    onSuccess: (created) => {
      store(created)
      onCreated(created)
    },
    // E.g. connected from another tab meanwhile: show it.
    onError: refresh,
  })

  return (
    <>
      <DialogHeader>
        <DialogTitle>Connect payment provider</DialogTitle>
        <DialogDescription>
          Temps reads your provider&apos;s webhooks. No API key needed.
        </DialogDescription>
      </DialogHeader>
      {error && !loading ? (
        <ReadFailure
          resource="Payment providers"
          error={error}
          onRetry={onRetry}
          embedded
        />
      ) : (
        <div className="flex flex-col gap-1.5">
          <Label htmlFor="revenue-provider">Provider</Label>
          {loading ? (
            <Skeleton className="h-9 w-full" />
          ) : (
            <Select value={provider} onValueChange={setChoice}>
              <SelectTrigger id="revenue-provider">
                <SelectValue placeholder="Select a provider" />
              </SelectTrigger>
              <SelectContent>
                {providers.length === 0 ? (
                  <div className="px-3 py-2 text-xs text-muted-foreground">
                    All supported providers are already connected.
                  </div>
                ) : (
                  providers.map((p) => (
                    <SelectItem key={p.name} value={p.name}>
                      {p.display_name}
                    </SelectItem>
                  ))
                )}
              </SelectContent>
            </Select>
          )}
        </div>
      )}
      {create.error && (
        <p role="alert" className="text-sm text-destructive">
          {getErrorMessage(create.error, 'Failed to create the integration')}
        </p>
      )}
      <DialogFooter className="gap-2">
        <Button type="button" variant="outline" onClick={onClose}>
          Cancel
        </Button>
        <Button
          type="button"
          disabled={provider === '' || create.isPending}
          onClick={() =>
            create.mutate({
              path: { project_id: projectId },
              body: { provider },
            })
          }
        >
          {create.isPending && <Loader2 className="mr-2 size-4 animate-spin" />}
          Get webhook URL
        </Button>
      </DialogFooter>
    </>
  )
}

const secretSchema = z.object({
  signingSecret: z.string().trim().min(1, 'Paste the signing secret'),
})

function RegisterWebhookStep({
  projectId,
  integration,
  displayName,
  events,
  eventsError,
  onRetryEvents,
  onSaved,
  onClose,
}: {
  projectId: number
  integration: IntegrationResponse
  displayName: string
  /** `undefined` while the provider's descriptor is being read. */
  events: string[] | undefined
  eventsError: unknown
  onRetryEvents: () => void
  onSaved: (integration: IntegrationResponse) => void
  onClose: () => void
}) {
  const { store, refresh } = useStoreIntegration(projectId)
  const guide = providerGuide(integration.provider, displayName)
  const form = useForm<z.infer<typeof secretSchema>>({
    resolver: zodResolver(secretSchema),
    defaultValues: { signingSecret: '' },
  })
  const invalid = form.formState.errors.signingSecret

  const save = useMutation({
    ...revenueUpdateSecretMutation(),
    onSuccess: (updated) => {
      form.reset()
      store(updated)
      onSaved(updated)
    },
    onError: refresh,
  })
  const submit = form.handleSubmit(({ signingSecret }) =>
    save.mutate({
      path: { project_id: projectId, integration_id: integration.id },
      body: { signing_secret: signingSecret },
    })
  )

  const eventsStep = (
    <SetupStep key="events" text={guide.events}>
      <RecommendedEvents
        events={events}
        error={eventsError}
        onRetry={onRetryEvents}
      />
    </SetupStep>
  )
  const urlStep = (
    <SetupStep key="url" text={guide.url}>
      <PublicCallbackUrl
        path={revenueWebhookPath(integration.webhook_path)}
        label="Copy webhook URL"
      />
      <UnreachableUrlWarning />
    </SetupStep>
  )

  return (
    <form onSubmit={submit} noValidate className="flex flex-col gap-4">
      <DialogHeader>
        <DialogTitle>Connect {displayName}</DialogTitle>
        <DialogDescription>
          Events are refused until the signing secret is saved. You can close
          this and finish later.
        </DialogDescription>
      </DialogHeader>
      <ol className="flex list-decimal flex-col gap-4 pl-5 text-sm marker:text-muted-foreground">
        {guide.start && <SetupStep text={guide.start} />}
        {eventsStep}
        {urlStep}
        <SetupStep text={guide.secret}>
          <Label htmlFor="revenue-signing-secret" className="sr-only">
            Signing secret
          </Label>
          <Input
            id="revenue-signing-secret"
            type="password"
            autoComplete="off"
            spellCheck={false}
            placeholder={guide.secretPlaceholder}
            aria-invalid={invalid ? true : undefined}
            aria-describedby="revenue-signing-secret-note"
            {...form.register('signingSecret')}
          />
          <p
            id="revenue-signing-secret-note"
            className="text-xs text-muted-foreground"
          >
            Stored encrypted and never shown again.
          </p>
          {invalid && (
            <p role="alert" className="text-sm text-destructive">
              {invalid.message}
            </p>
          )}
          {save.error && !invalid && (
            <p role="alert" className="text-sm text-destructive">
              {saveFailure(save.error)}
            </p>
          )}
        </SetupStep>
      </ol>
      <DialogFooter className="gap-2">
        <Button type="button" variant="outline" onClick={onClose}>
          Finish later
        </Button>
        <Button type="submit" disabled={save.isPending}>
          {save.isPending && <Loader2 className="mr-2 size-4 animate-spin" />}
          Save secret
        </Button>
      </DialogFooter>
    </form>
  )
}

function saveFailure(error: unknown): string {
  if (httpStatusOf(error) === 404) {
    return 'This integration was deleted. Close this and connect the provider again.'
  }
  return getErrorMessage(error, 'Failed to save the signing secret')
}

function SetupStep({
  text,
  children,
}: {
  text: ReactNode
  children?: ReactNode
}) {
  return (
    <li>
      <div className="flex min-w-0 flex-col gap-2">
        <p>{text}</p>
        {children}
      </div>
    </li>
  )
}

/** The provider cannot deliver to a URL Temps knows is not public. */
function UnreachableUrlWarning() {
  const { status } = usePublicIngress()
  if (!status || status.configured) return null
  return (
    <p role="alert" className="text-xs text-warning-strong">
      {status.reason ?? 'Third parties cannot reach this URL.'}{' '}
      {isInternalConsolePath(status.setup_path) && (
        <Link to={status.setup_path} className="underline">
          Set a public URL
        </Link>
      )}
    </p>
  )
}

/** Every event to subscribe to, never a sample of them. */
function RecommendedEvents({
  events,
  error,
  onRetry,
}: {
  events: string[] | undefined
  error: unknown
  onRetry: () => void
}) {
  if (events === undefined && error) {
    return (
      <ReadFailure
        resource="Recommended events"
        error={error}
        onRetry={onRetry}
        embedded
      />
    )
  }
  if (events === undefined) return <Skeleton className="h-20 w-full" />
  return (
    <div className="flex min-w-0 items-start gap-2 rounded bg-muted px-2 py-1.5">
      <ul
        aria-label="Recommended events"
        className="flex min-w-0 flex-1 flex-col gap-0.5 text-xs"
      >
        {events.map((event) => (
          <li key={event}>
            <code className="[overflow-wrap:anywhere]">{event}</code>
          </li>
        ))}
      </ul>
      <CopyButton value={events.join('\n')} label="Copy all events" />
    </div>
  )
}

function ConnectedStep({
  displayName,
  onClose,
}: {
  displayName: string
  onClose: () => void
}) {
  return (
    <>
      <DialogHeader>
        <DialogTitle>{displayName} connected</DialogTitle>
        <DialogDescription>
          The signing secret is saved. The integration turns active with its
          first event.
        </DialogDescription>
      </DialogHeader>
      <DialogFooter>
        <Button type="button" onClick={onClose}>
          Done
        </Button>
      </DialogFooter>
    </>
  )
}
