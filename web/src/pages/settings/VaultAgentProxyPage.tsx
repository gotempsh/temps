// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useEffect } from 'react'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { Link } from 'react-router'
import { zodResolver } from '@hookform/resolvers/zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { toast } from 'sonner'
import { z } from 'zod'

import {
  Button,
  Callout,
  PageHeader,
  SaveRow,
  SettingsGroup,
} from '@temps-sdk/ds'
import {
  updateAgentProxy,
  type AgentProxyStatus,
  type PatchAgentProxySettings,
} from '@/api/client'
import { getAgentProxyOptions } from '@/api/client/@tanstack/react-query.gen'
import { SettingsFormSkeleton } from '@/components/settings/SettingsFormSkeleton'
import { AGENT_KEY_CREATE_PATH } from '@/components/service-access/agent-keys'
import { HighlightedCode } from '@/components/ui/code-block'
import { CopyButton } from '@/components/ui/copy-button'
import { Input } from '@/components/ui/input'
import { Label } from '@/components/ui/label'
import { ReadFailure } from '@/components/ui/read-failure'
import { Switch } from '@/components/ui/switch'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { problemDetail } from '@/lib/api-problem'
import { isForbiddenRead } from '@/lib/read-failure'
import {
  bindScope,
  DEFAULT_BIND_ADDRESS,
  isIpAddress,
} from './vault-agent-proxy-address'

/** The server's rule: a host name or IP address, nothing else. */
const HOST_PATTERN = /^[A-Za-z0-9.\-:[\]]*$/

const formSchema = z.object({
  enabled: z.boolean(),
  port: z
    .number({ error: 'Enter a number' })
    .int('Enter a whole number')
    .min(1, 'Use a port from 1 to 65535')
    .max(65535, 'Use a port from 1 to 65535'),
  public_host: z
    .string()
    .trim()
    .max(253, 'Use at most 253 characters')
    .regex(
      HOST_PATTERN,
      'Enter a host name or IP address, without a scheme, port or path'
    ),
  bind_address: z
    .string()
    .trim()
    .refine(isIpAddress, 'Enter an IP address of this server, without a port'),
})

type FormData = z.infer<typeof formSchema>

function toForm(status: AgentProxyStatus): FormData {
  return {
    enabled: status.enabled,
    port: status.port,
    public_host: status.public_host,
    bind_address: status.bind_address,
  }
}

function exampleCommand(): string {
  const origin =
    typeof window === 'undefined'
      ? 'https://temps.example.com'
      : window.location.origin
  return `TEMPS_URL=${origin} bunx @temps-sdk/cli vault run -- claude`
}

/** What the proxy is for, shown while it is off. */
function Onboarding() {
  const command = exampleCommand()
  return (
    <div className="rounded-lg border border-dashed p-4">
      <h2 className="text-sm font-medium">What this does</h2>
      <p className="mt-1 text-sm text-muted-foreground">
        A coding agent on a laptop runs under <code>temps vault run</code> with
        an agent key. Its HTTPS requests pass through this listener, where Temps
        swaps a placeholder for the real provider key. The agent never holds the
        key.
      </p>
      <div className="mt-3 flex items-start justify-between gap-2 rounded-md bg-muted p-3">
        <pre className="min-w-0 whitespace-pre-wrap text-xs leading-relaxed [overflow-wrap:anywhere]">
          <HighlightedCode code={command} language="bash" />
        </pre>
        <CopyButton
          value={command}
          minimal
          label="Copy example command"
          className="shrink-0 rounded p-1"
        />
      </div>
    </div>
  )
}

function ProxyState({ status }: { status: AgentProxyStatus }) {
  if (!status.enabled) return <Onboarding />
  if (status.listening && !status.reason && status.effective_host) {
    const address = `${status.effective_host}:${status.port}`
    return (
      <Callout tone="success" title="Listening">
        <div className="space-y-2">
          <p className="flex flex-wrap items-center gap-1">
            Agents connect to <code>{address}</code>
            <CopyButton value={address} minimal label="Copy address" />
          </p>
          <Button variant="outline" size="sm" asChild>
            <Link to={AGENT_KEY_CREATE_PATH}>Issue agent key</Link>
          </Button>
        </div>
      </Callout>
    )
  }
  return (
    <Callout tone="warning" title="Not listening">
      {status.reason ?? 'The listener is starting.'}
    </Callout>
  )
}

/**
 * The public listener outside agents connect through (ADR-132). Saving
 * starts, moves or stops it at once; no restart.
 */
export function VaultAgentProxyPage() {
  usePageTitle('Vault agent proxy')
  const { setBreadcrumbs } = useBreadcrumbs()
  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Vault agent proxy' },
    ])
  }, [setBreadcrumbs])
  const queryClient = useQueryClient()
  const status = useQuery({
    ...getAgentProxyOptions(),
    // Watch a listener that was just turned on until it reports a result.
    refetchInterval: (query) =>
      query.state.data?.enabled && !query.state.data.listening ? 3000 : false,
  })
  const form = useForm<FormData>({
    resolver: zodResolver(formSchema),
    defaultValues: status.data
      ? toForm(status.data)
      : {
          enabled: false,
          port: 7443,
          public_host: '',
          bind_address: DEFAULT_BIND_ADDRESS,
        },
  })
  const { isDirty } = form.formState
  useEffect(() => {
    // Polling must not overwrite what the admin is typing.
    if (status.data && !isDirty) form.reset(toForm(status.data))
  }, [status.data, isDirty, form])
  const enabled = useWatch({ control: form.control, name: 'enabled' })
  const port = useWatch({ control: form.control, name: 'port' })
  const bindAddress = useWatch({ control: form.control, name: 'bind_address' })

  const save = useMutation({
    mutationFn: (body: PatchAgentProxySettings) =>
      updateAgentProxy({ body, throwOnError: true }).then((r) => r.data),
    onSuccess: (next, body) => {
      queryClient.setQueryData(getAgentProxyOptions().queryKey, next)
      form.reset(toForm(next))
      toast.success('Vault agent proxy saved', {
        description:
          next.listening && !next.reason
            ? `Listening on ${next.effective_host}:${next.port}`
            : body.enabled
              ? (next.reason ?? undefined)
              : 'The listener is stopped.',
      })
    },
  })

  if (status.isPending)
    return (
      <SettingsFormSkeleton
        title="Vault agent proxy"
        label="Loading vault agent proxy settings"
      />
    )
  if (status.isError)
    return (
      <div className="space-y-6">
        <PageHeader title="Vault agent proxy" />
        <ReadFailure
          resource="Vault agent proxy"
          error={status.error}
          onRetry={
            isForbiddenRead(status.error)
              ? undefined
              : () => void status.refetch()
          }
          retrying={status.isFetching}
        />
      </div>
    )

  const errors = form.formState.errors
  return (
    <form
      noValidate
      onSubmit={form.handleSubmit((values) => save.mutate(values))}
      className="space-y-10"
    >
      <PageHeader
        title="Vault agent proxy"
        description="The public listener agents connect through with temps vault run."
      />
      <ProxyState status={status.data} />
      <fieldset
        disabled={save.isPending}
        className="min-w-0 max-w-5xl space-y-10 disabled:opacity-70"
      >
        <SettingsGroup title="Listener">
          <div className="flex items-start justify-between gap-4">
            <div className="space-y-1">
              <Label htmlFor="agent-proxy-enabled">
                Accept agent connections
              </Label>
              <p className="text-xs text-muted-foreground">
                Opens TCP port {Number.isFinite(port) ? port : '—'} on{' '}
                {isIpAddress(bindAddress?.trim() ?? '')
                  ? bindScope(bindAddress.trim())
                  : 'the bind address below'}{' '}
                of this server. Allow it in your firewall. A connection without
                a live session token is refused before anything is forwarded.
              </p>
            </div>
            <Controller
              control={form.control}
              name="enabled"
              render={({ field }) => (
                <Switch
                  id="agent-proxy-enabled"
                  checked={field.value}
                  onCheckedChange={field.onChange}
                />
              )}
            />
          </div>
          <div className="grid gap-6 sm:grid-cols-2">
            <div className="space-y-2">
              <Label htmlFor="agent-proxy-port">Port</Label>
              <Input
                id="agent-proxy-port"
                type="number"
                min={1}
                max={65535}
                aria-invalid={!!errors.port}
                {...form.register('port', { valueAsNumber: true })}
              />
              <p className="text-xs text-muted-foreground">Default 7443.</p>
              {errors.port && (
                <p className="text-xs text-destructive">
                  {errors.port.message}
                </p>
              )}
            </div>
            <div className="space-y-2">
              <Label htmlFor="agent-proxy-host">Public host</Label>
              <Input
                id="agent-proxy-host"
                placeholder="temps.example.com"
                autoComplete="off"
                spellCheck={false}
                aria-invalid={!!errors.public_host}
                {...form.register('public_host')}
              />
              <p className="text-xs text-muted-foreground">
                Host name or IP address, without scheme, port or path. Leave
                empty to use the external URL&apos;s host.{' '}
                {status.data.effective_host ? (
                  `Effective host: ${status.data.effective_host}.`
                ) : (
                  <>
                    No host can be derived.{' '}
                    <Link className="underline" to="/settings">
                      Set external URL
                    </Link>
                  </>
                )}
              </p>
              {errors.public_host && (
                <p className="text-xs text-destructive">
                  {errors.public_host.message}
                </p>
              )}
            </div>
          </div>
          <div className="grid gap-6 sm:grid-cols-2">
            <div className="space-y-2">
              <Label htmlFor="agent-proxy-bind">Bind address</Label>
              <Input
                id="agent-proxy-bind"
                placeholder={DEFAULT_BIND_ADDRESS}
                autoComplete="off"
                spellCheck={false}
                aria-invalid={!!errors.bind_address}
                {...form.register('bind_address')}
              />
              <p className="text-xs text-muted-foreground">
                Default 0.0.0.0, every IPv4 interface. Use :: for every
                interface, or one interface&apos;s address to keep the port off
                the others.
              </p>
              {errors.bind_address && (
                <p className="text-xs text-destructive">
                  {errors.bind_address.message}
                </p>
              )}
            </div>
          </div>
          {enabled && !status.data.enabled && (
            <p className="text-xs text-muted-foreground">
              Saving starts the listener right away.
            </p>
          )}
        </SettingsGroup>
      </fieldset>
      {save.isError && (
        <Callout tone="error" title="Could not save">
          {problemDetail(save.error, 'Check the fields and retry.')}
        </Callout>
      )}
      <SaveRow sticky dirty={isDirty} saving={save.isPending} />
    </form>
  )
}
