// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
import { useEffect, useMemo, useState } from 'react'
import { Link } from 'react-router'
import { Controller, useForm, useWatch } from 'react-hook-form'
import { zodResolver } from '@hookform/resolvers/zod'
import { z } from 'zod'
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { Check, KeyRound } from 'lucide-react'
import { toast } from 'sonner'
import { Button, Skeleton } from '@temps-sdk/ui'
import { Callout, Field, PageState, ResponsivePagination } from '@temps-sdk/ds'
import {
  issueAgentKey,
  type AccessBundleResponse,
  type AccessServiceResponse,
  type IssuedAgentKeyResponse,
} from '@/api/client'
import {
  generalAccessCapabilityOptions,
  getAccessVaultGeneralOptions,
  listAccessBundlesGeneralOptions,
  listAccessVaultsGeneralOptions,
} from '@/api/client/@tanstack/react-query.gen'
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card'
import { Input } from '@/components/ui/input'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { problemDetail } from '@/lib/api-problem'
import { isStepUpRequired } from '@/lib/sensitiveActionProblem'
import { cn } from '@/lib/utils'
import { earliestExpiryDate, expiryFromDateInput } from '@/pages/api-key-expiry'
import { MAX_API_KEY_NAME_LENGTH } from '@/pages/api-key-link'
import { ServiceLogoStrip } from './service-providers'
import { formatLifetime } from './lifetime'
import { AgentProxyNotice } from './AgentProxyNotice'
import {
  AGENT_KEY_EXPIRY_LABELS,
  AGENT_KEY_EXPIRY_PRESETS,
  DEFAULT_AGENT_KEY_EXPIRY,
  agentKeyDateAllowed,
  agentKeyExpiryFromPreset,
  agentKeyMaxDate,
  invalidateAgentKeyQueries,
  type AgentKeyExpiryPreset,
} from './agent-keys'

const CUSTOM_DATE = 'custom'
const PAGE_SIZE = 20

const formSchema = z
  .object({
    name: z
      .string()
      .trim()
      .min(1, 'Name the key')
      .max(MAX_API_KEY_NAME_LENGTH, 'Use a shorter name'),
    vault_id: z.string().min(1, 'Choose a vault'),
    bundle_id: z.string().min(1, 'Choose a bundle'),
    expiry: z.enum([...AGENT_KEY_EXPIRY_PRESETS, CUSTOM_DATE]),
    custom_date: z.string(),
  })
  .superRefine((values, ctx) => {
    if (
      values.expiry === CUSTOM_DATE &&
      !agentKeyDateAllowed(values.custom_date, earliestExpiryDate())
    )
      ctx.addIssue({
        code: 'custom',
        path: ['custom_date'],
        message: 'Choose an expiration date within 90 days',
      })
  })

type FormValues = z.infer<typeof formSchema>

/** What the issued key was for, so the result can name it. */
export interface AgentKeyIssuedContext {
  vaultName: string
  bundleName: string
}

const cardClass = (checked: boolean) =>
  cn(
    'rounded-md border p-3 text-left text-sm transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring',
    checked ? 'border-primary bg-primary/5' : 'hover:border-primary/50'
  )

function problemStatus(error: unknown): number | undefined {
  if (error && typeof error === 'object') {
    const status = (error as { status?: unknown }).status
    if (typeof status === 'number') return status
  }
  return undefined
}

function CardsSkeleton({ label }: { label: string }) {
  return (
    <div
      role="status"
      aria-label={label}
      className="grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3"
    >
      {[0, 1, 2].map((i) => (
        <div key={i} className="space-y-2 rounded-md border p-3">
          <Skeleton className="h-4 w-32" />
          <Skeleton className="h-6 w-20" />
        </div>
      ))}
    </div>
  )
}

/**
 * Issue an agent key (`tkv_`) scoped to one bundle of one vault. Used on the
 * API key page (any vault) and on a vault's own page (`vaultId` fixed).
 */
export function AgentKeyForm({
  vaultId,
  initialVaultId,
  initialBundleId,
  active = true,
  cancel,
  onIssued,
}: {
  /** Fixes the vault and hides the vault picker. */
  vaultId?: string
  initialVaultId?: string
  initialBundleId?: string
  active?: boolean
  /** The Cancel button. */
  cancel: React.ReactNode
  onIssued: (
    issued: IssuedAgentKeyResponse,
    context: AgentKeyIssuedContext
  ) => void
}) {
  const client = useQueryClient()
  const [vaultPage, setVaultPage] = useState(1)
  const [bundlePage, setBundlePage] = useState(1)
  const form = useForm<FormValues>({
    resolver: zodResolver(formSchema),
    defaultValues: {
      name: '',
      vault_id: vaultId ?? initialVaultId ?? '',
      bundle_id: initialBundleId ?? '',
      expiry: DEFAULT_AGENT_KEY_EXPIRY,
      custom_date: '',
    },
  })
  const selectedVault = useWatch({ control: form.control, name: 'vault_id' })
  const selectedBundle = useWatch({ control: form.control, name: 'bundle_id' })
  const expiry = useWatch({ control: form.control, name: 'expiry' })

  const capability = useQuery({
    ...generalAccessCapabilityOptions(),
    enabled: active,
  })
  const canManage = capability.data?.can_manage_services === true
  const vaults = useQuery({
    ...listAccessVaultsGeneralOptions({
      query: { page: vaultPage, page_size: PAGE_SIZE },
    }),
    enabled: active && canManage && !vaultId,
  })
  const vault = useQuery({
    ...getAccessVaultGeneralOptions({ path: { vault_id: selectedVault } }),
    enabled: active && canManage && selectedVault !== '',
  })
  const bundles = useQuery({
    ...listAccessBundlesGeneralOptions({
      path: { vault_id: selectedVault },
      query: { page: bundlePage, page_size: PAGE_SIZE },
    }),
    enabled: active && canManage && selectedVault !== '',
  })

  // A bundle from another vault (or one a link named that is not on this
  // page) is no choice at all.
  useEffect(() => {
    if (!bundles.isSuccess || !selectedBundle) return
    const known = bundles.data.items.some((b) => b.id === selectedBundle)
    if (!known && bundles.data.total <= PAGE_SIZE)
      form.setValue('bundle_id', '')
  }, [bundles.isSuccess, bundles.data, selectedBundle, form])

  const services: AccessServiceResponse[] = useMemo(
    () => vault.data?.services ?? [],
    [vault.data]
  )
  const chosenBundle: AccessBundleResponse | undefined =
    bundles.data?.items.find((b) => b.id === selectedBundle)
  const chosenServices = chosenBundle
    ? services.filter((s) => chosenBundle.service_ids.includes(s.id))
    : []
  const bundleBlocked = chosenServices.some(
    (s) => !s.enabled || !s.has_credential
  )
  // A GitHub repository service uses this instance's GitHub connection,
  // which an agent outside Temps cannot use: its sessions are refused.
  const bundleHasGithub = chosenServices.some(
    (s) => !!s.policy.github_repository
  )

  // Issuing a key is a sensitive action: an administrator with MFA verifies
  // it in a dialog, and the key is then issued without a second submit.
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const issue = useMutation({
    mutationFn: (values: FormValues) =>
      issueAgentKey({
        path: { vault_id: values.vault_id },
        body: {
          name: values.name,
          bundle_id: values.bundle_id,
          expires_at:
            values.expiry === CUSTOM_DATE
              ? (expiryFromDateInput(values.custom_date) ?? '')
              : agentKeyExpiryFromPreset(values.expiry),
        },
        throwOnError: true,
      }).then((response) => response.data),
    onSuccess: (issued) => {
      toast.success('Agent key created')
      void invalidateAgentKeyQueries(client)
      onIssued(issued, {
        vaultName: vault.data?.vault.name ?? issued.key.vault_id,
        bundleName: issued.key.bundle_name,
      })
    },
    onError: (error, values) => {
      if (handleSensitiveActionError(error, () => issue.mutate(values))) return
      if (problemStatus(error) === 409)
        form.setError('name', {
          message: problemDetail(error, 'A key with this name exists'),
        })
    },
  })

  if (capability.isPending)
    return <CardsSkeleton label="Loading agent key form" />
  if (capability.isError)
    return (
      <Callout tone="error" title="Could not check your vault permissions">
        <div className="space-y-2">
          <p>{problemDetail(capability.error, 'The request failed.')}</p>
          <Button type="button" onClick={() => void capability.refetch()}>
            Retry
          </Button>
        </div>
      </Callout>
    )
  if (!canManage)
    return (
      <Callout title="Instance administrator permission is required">
        An administrator issues agent keys from a vault.
      </Callout>
    )
  if (!vaultId && vaults.isSuccess && vaults.data.total === 0)
    return (
      <PageState
        variant="not-set-up"
        size="compact"
        icon={KeyRound}
        title="Agent vault access"
        requirement="No vault exists yet. A vault holds the provider key the agent uses."
        example="Let a coding agent on your laptop call the Anthropic API without holding the key"
        settingsHref="/vault"
        settingsLabel="Set up a vault"
      />
    )

  const errors = form.formState.errors
  const submitError =
    issue.isError &&
    problemStatus(issue.error) !== 409 &&
    !isStepUpRequired(issue.error)
      ? issue.error
      : null

  return (
    <>
      {/* Outside the form: the dialog's own submit must not reach it. */}
      {verificationDialog}
      <form
        className="space-y-6"
        noValidate
        onSubmit={form.handleSubmit((values) => {
          if (!issue.isPending) issue.mutate(values)
        })}
      >
        <Card>
          <CardHeader>
            <CardTitle className="text-base">Agent vault access</CardTitle>
          </CardHeader>
          <CardContent className="space-y-6">
            <AgentProxyNotice active={active} />
            <Field label="Name" error={errors.name?.message}>
              {(props) => (
                <Input
                  {...form.register('name')}
                  {...props}
                  placeholder="laptop-claude"
                  maxLength={MAX_API_KEY_NAME_LENGTH}
                  className="md:max-w-md"
                  autoComplete="off"
                />
              )}
            </Field>

            {!vaultId && (
              <section aria-label="Vault" className="space-y-2">
                <h3 className="text-sm font-medium">Vault</h3>
                {vaults.isError ? (
                  <Callout tone="error" title="Could not load vaults">
                    <Button type="button" onClick={() => void vaults.refetch()}>
                      Retry
                    </Button>
                  </Callout>
                ) : vaults.isPending ? (
                  <CardsSkeleton label="Loading vaults" />
                ) : (
                  <Controller
                    control={form.control}
                    name="vault_id"
                    render={({ field }) => (
                      <div
                        role="radiogroup"
                        aria-label="Vault"
                        className="grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3"
                      >
                        {vaults.data.items.map(({ vault: v, services: vs }) => (
                          <button
                            key={v.id}
                            type="button"
                            role="radio"
                            aria-checked={field.value === v.id}
                            onClick={() => {
                              if (field.value === v.id) return
                              field.onChange(v.id)
                              form.setValue('bundle_id', '')
                              setBundlePage(1)
                            }}
                            className={cardClass(field.value === v.id)}
                          >
                            <span className="flex items-center justify-between gap-2 font-medium [overflow-wrap:anywhere]">
                              {v.name}
                              {field.value === v.id && (
                                <Check aria-hidden="true" className="size-4" />
                              )}
                            </span>
                            <span className="mt-2 block">
                              <ServiceLogoStrip
                                services={vs}
                                total={v.service_ids.length}
                              />
                            </span>
                          </button>
                        ))}
                      </div>
                    )}
                  />
                )}
                {(vaults.data?.total ?? 0) > PAGE_SIZE && (
                  <ResponsivePagination
                    page={vaultPage}
                    pageSize={PAGE_SIZE}
                    total={vaults.data?.total ?? 0}
                    totalPages={Math.ceil(
                      (vaults.data?.total ?? 0) / PAGE_SIZE
                    )}
                    onPageChange={setVaultPage}
                  />
                )}
                {errors.vault_id && (
                  <p className="text-xs text-destructive">
                    {errors.vault_id.message}
                  </p>
                )}
              </section>
            )}

            {selectedVault !== '' && (
              <section aria-label="Access bundle" className="space-y-2">
                <h3 className="text-sm font-medium">Access bundle</h3>
                {bundles.isError ? (
                  <Callout tone="error" title="Could not load access bundles">
                    <Button
                      type="button"
                      onClick={() => void bundles.refetch()}
                    >
                      Retry
                    </Button>
                  </Callout>
                ) : bundles.isPending ? (
                  <CardsSkeleton label="Loading access bundles" />
                ) : bundles.data.total === 0 ? (
                  <p className="text-sm text-muted-foreground">
                    This vault has no access bundle.{' '}
                    <Link
                      className="font-medium text-foreground underline"
                      to={`/vault/vaults/${encodeURIComponent(selectedVault)}/bundles/new`}
                    >
                      Create access bundle
                    </Link>
                  </p>
                ) : (
                  <Controller
                    control={form.control}
                    name="bundle_id"
                    render={({ field }) => (
                      <div
                        role="radiogroup"
                        aria-label="Access bundle"
                        className="grid grid-cols-1 gap-2 md:grid-cols-2 lg:grid-cols-3"
                      >
                        {bundles.data.items.map((b) => (
                          <button
                            key={b.id}
                            type="button"
                            role="radio"
                            aria-checked={field.value === b.id}
                            onClick={() => field.onChange(b.id)}
                            className={cardClass(field.value === b.id)}
                          >
                            <span className="flex items-center justify-between gap-2 font-medium [overflow-wrap:anywhere]">
                              {b.name}
                              {field.value === b.id && (
                                <Check aria-hidden="true" className="size-4" />
                              )}
                            </span>
                            <span className="mt-2 block">
                              <ServiceLogoStrip
                                services={services.filter((s) =>
                                  b.service_ids.includes(s.id)
                                )}
                                total={b.service_ids.length}
                              />
                            </span>
                            <span className="mt-2 block text-xs text-muted-foreground">
                              Sessions up to {formatLifetime(b.ttl_seconds)}
                            </span>
                          </button>
                        ))}
                      </div>
                    )}
                  />
                )}
                {(bundles.data?.total ?? 0) > PAGE_SIZE && (
                  <ResponsivePagination
                    page={bundlePage}
                    pageSize={PAGE_SIZE}
                    total={bundles.data?.total ?? 0}
                    totalPages={Math.ceil(
                      (bundles.data?.total ?? 0) / PAGE_SIZE
                    )}
                    onPageChange={setBundlePage}
                  />
                )}
                {errors.bundle_id && (
                  <p className="text-xs text-destructive">
                    {errors.bundle_id.message}
                  </p>
                )}
                {bundleHasGithub ? (
                  <Callout tone="warning" title="Agents cannot use this bundle">
                    It holds a GitHub repository service, which uses this
                    instance&apos;s GitHub connection. Choose a bundle without
                    one.
                  </Callout>
                ) : (
                  bundleBlocked && (
                    <Callout tone="warning" title="Sessions will be refused">
                      Sessions are refused until every service in this bundle is
                      enabled and has a credential.
                    </Callout>
                  )
                )}
              </section>
            )}

            <Field
              label="Expires in"
              description="Required. 90 days at most."
              error={errors.custom_date?.message}
            >
              {(props) => (
                <div className="space-y-2">
                  <Controller
                    control={form.control}
                    name="expiry"
                    render={({ field }) => (
                      <Select
                        value={field.value}
                        onValueChange={(value) =>
                          field.onChange(
                            value as AgentKeyExpiryPreset | typeof CUSTOM_DATE
                          )
                        }
                      >
                        <SelectTrigger
                          id={props.id}
                          aria-describedby={props['aria-describedby']}
                          className="w-full sm:w-[240px]"
                        >
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          {AGENT_KEY_EXPIRY_PRESETS.map((preset) => (
                            <SelectItem key={preset} value={preset}>
                              {AGENT_KEY_EXPIRY_LABELS[preset]}
                            </SelectItem>
                          ))}
                          <SelectItem value={CUSTOM_DATE}>
                            Custom date
                          </SelectItem>
                        </SelectContent>
                      </Select>
                    )}
                  />
                  {expiry === CUSTOM_DATE && (
                    <Input
                      aria-label="Expiration date"
                      aria-invalid={props['aria-invalid']}
                      type="date"
                      min={earliestExpiryDate()}
                      max={agentKeyMaxDate()}
                      className="w-full sm:w-[240px]"
                      {...form.register('custom_date')}
                    />
                  )}
                </div>
              )}
            </Field>
          </CardContent>
        </Card>

        {submitError !== null && (
          <Callout tone="error" title="Could not create agent key">
            {problemDetail(submitError, 'Check the form and retry.')}
          </Callout>
        )}

        <div className="flex flex-col-reverse gap-2 sm:flex-row sm:justify-end">
          {cancel}
          <Button type="submit" aria-disabled={issue.isPending}>
            {issue.isPending ? 'Creating…' : 'Create key'}
          </Button>
        </div>
      </form>
    </>
  )
}
