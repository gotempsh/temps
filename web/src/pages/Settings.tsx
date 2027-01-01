// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { SettingsLoadFailure } from '@/components/settings/SettingsLoadFailure'
import { isForbiddenRead } from '@/lib/read-failure'
import { Button, Disclosure, Field, FormErrors, SaveRow } from '@temps-sdk/ds'

import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { CloudSuppliedUrlNote } from '@/components/settings/CloudSuppliedUrlNote'
import { ControlPlaneReachSummary } from '@/components/settings/ControlPlaneReachSummary'
import { SettingsSection } from '@/components/ui/settings-section'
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
import { Switch } from '@/components/ui/switch'
import type {
  CertificateKeyAlgorithm,
  PublicIngressStatusResponse,
} from '@/api/client/types.gen'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { usePublicIngress } from '@/hooks/usePublicIngress'
import {
  useSettingsPage,
  useUpdateSettings,
  type PlatformSettings,
} from '@/hooks/useSettings'
import { client } from '@/api/client/client.gen'
import {
  getControlPlaneReachQueryKey,
  getPreviewDomainStatusQueryKey,
  getPublicIngressStatusQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { PreviewDomainStatus } from '@/components/settings/PreviewDomainStatus'
import { AlertTriangle, Loader2, RefreshCw, ShieldCheck } from 'lucide-react'
import { useEffect, useState } from 'react'
import { useQueryClient } from '@tanstack/react-query'
import { useForm, useWatch } from 'react-hook-form'
import { useLocation } from 'react-router'
import { toast } from 'sonner'
import { PageHeader } from '@/components/layout/PageContainer'
import { ExternalScreenshotNote } from '@/components/settings/ExternalScreenshotNote'
import { LocalScreenshotNote } from '@/components/settings/LocalScreenshotNote'
import { scrollToElementId } from '@/lib/scroll-to-element'

type SettingsFormData = Pick<
  PlatformSettings,
  | 'external_url'
  | 'internal_url'
  | 'public_ingress_url'
  | 'preview_domain'
  | 'edge_target'
  | 'screenshots'
  | 'letsencrypt'
  | 'console_force_https'
>

function optionalString(value: string | null | undefined): string | null {
  const trimmed = value?.trim() ?? ''
  return trimmed.length > 0 ? trimmed : null
}

/**
 * Client-side mirror of the server's public ingress URL rules, so a typo is
 * caught before the save round-trip. The server stays authoritative: it also
 * refuses unreachable hosts and hostnames a project already uses.
 */
function validatePublicIngressUrl(value: string | null | undefined) {
  const trimmed = value?.trim() ?? ''
  if (!trimmed) return true // optional — falls back to the external URL
  if (!trimmed.startsWith('http://') && !trimmed.startsWith('https://'))
    return 'Must start with http:// or https://'
  if (trimmed.includes('#') || trimmed.includes('?'))
    return 'Must not contain # or ? characters'
  try {
    const parsed = new URL(trimmed)
    if (parsed.pathname !== '/' && parsed.pathname !== '')
      return 'Must be a bare origin such as https://hooks.example.com, without a path'
  } catch {
    return 'Must be a valid URL'
  }
  return true
}

/**
 * States where callbacks currently go and whether they can arrive, under the
 * public ingress field. Always rendered: an unset field is the common case and
 * the operator still needs to see which URL providers are being given.
 */
function PublicIngressSummary({
  status,
  isPending,
}: {
  status: PublicIngressStatusResponse | undefined
  isPending: boolean
}) {
  if (isPending) {
    return <Skeleton className="mt-2 h-4 w-72 max-w-full" />
  }
  if (!status) return null

  return (
    <div className="mt-2 space-y-2">
      <p className="text-sm text-muted-foreground">
        Callbacks are currently sent to{' '}
        <code className="rounded bg-muted px-1 py-0.5 text-xs">
          {status.effective_url}
        </code>
        {status.source === 'external_url_fallback'
          ? ' (the external URL, because no public ingress URL is set).'
          : '.'}
      </p>
      {!status.configured && (
        <Alert variant="warning">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>Third parties cannot reach this URL</AlertTitle>
          <AlertDescription>{status.reason}</AlertDescription>
        </Alert>
      )}
      {status.preview_domain_conflict && (
        <Alert variant="warning">
          <AlertTriangle className="h-4 w-4" />
          <AlertTitle>
            Public ingress URL is inside the preview domain
          </AlertTitle>
          <AlertDescription className="[overflow-wrap:anywhere]">
            {status.preview_domain_conflict}
          </AlertDescription>
        </Alert>
      )}
    </div>
  )
}

export function Settings() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const { data: settings, isLoading, error, refetch } = useSettingsPage()
  const updateSettings = useUpdateSettings()
  const queryClient = useQueryClient()
  const location = useLocation()
  const publicIngress = usePublicIngress()
  const [isRefreshingRoutes, setIsRefreshingRoutes] = useState(false)

  const {
    register,
    handleSubmit,
    control,
    formState: { isDirty, isSubmitting, errors },
    reset,
    setValue,
  } = useForm<SettingsFormData>({
    defaultValues: {
      external_url: '',
      internal_url: '',
      public_ingress_url: '',
      preview_domain: 'localho.st',
      edge_target: '',
      console_force_https: null,
      screenshots: {
        enabled: false,
        provider: 'local',
        url: '',
      },
      letsencrypt: {
        email: '',
        environment: 'production',
        key_algorithm: 'ecdsa-p384',
      },
    },
  })

  const screenshots = useWatch({ control, name: 'screenshots' })
  const consoleForceHttps = useWatch({ control, name: 'console_force_https' })
  // Tri-state, so a Switch can't represent it: null ("inherit the certificate
  // heuristic") is a genuinely different answer from false ("never redirect").
  const consoleForceHttpsValue =
    consoleForceHttps === null || consoleForceHttps === undefined
      ? 'auto'
      : consoleForceHttps
        ? 'always'
        : 'never'
  const letsencryptEnvironment = useWatch({
    control,
    name: 'letsencrypt.environment',
  })
  const certificateKeyAlgorithm = useWatch({
    control,
    name: 'letsencrypt.key_algorithm',
  })

  useEffect(() => {
    setBreadcrumbs([{ label: 'Settings' }])
  }, [setBreadcrumbs])

  usePageTitle('Settings')

  useEffect(() => {
    if (settings) {
      reset({
        external_url: settings.external_url || '',
        internal_url: settings.internal_url || '',
        public_ingress_url: settings.public_ingress_url || '',
        preview_domain: settings.preview_domain || 'localho.st',
        edge_target: settings.edge_target || '',
        console_force_https: settings.console_force_https ?? null,
        screenshots: settings.screenshots || {
          enabled: false,
          provider: 'local',
          url: '',
        },
        letsencrypt: {
          email: settings.letsencrypt?.email || '',
          environment: settings.letsencrypt?.environment || 'production',
          key_algorithm: settings.letsencrypt?.key_algorithm || 'ecdsa-p384',
        },
      })
    }
  }, [settings, reset])

  // Onboarding links from other pages land on `/settings#public-ingress`;
  // bring the field into view once the form has rendered.
  const settingsLoaded = Boolean(settings)
  useEffect(() => {
    if (!settingsLoaded || location.hash !== '#public-ingress') return
    scrollToElementId('public-ingress', { block: 'center' })
  }, [settingsLoaded, location.hash])

  const onSubmit = async (data: SettingsFormData) => {
    try {
      const normalized: SettingsFormData = {
        ...data,
        edge_target: optionalString(data.edge_target),
        public_ingress_url: optionalString(data.public_ingress_url),
      }
      await updateSettings.mutateAsync(normalized)
      reset({
        ...normalized,
        edge_target: normalized.edge_target || '',
        public_ingress_url: normalized.public_ingress_url || '',
      })
      // The address deployed apps are given, shown under the field, and the
      // effective callback URL are derived from what was just saved.
      await Promise.all(
        [
          getControlPlaneReachQueryKey(),
          getPublicIngressStatusQueryKey(),
          getPreviewDomainStatusQueryKey(),
        ].map((queryKey) => queryClient.invalidateQueries({ queryKey }))
      )
      toast.success('Settings saved successfully')
    } catch {
      // useUpdateSettings already toasts this failure, with the server's reason.
    }
  }

  if (isLoading) {
    return (
      <div className="flex items-center justify-center min-h-[400px]">
        <Loader2 className="h-8 w-8 animate-spin" />
      </div>
    )
  }

  if (error) {
    return (
      <SettingsLoadFailure
        error={error}
        onRetry={isForbiddenRead(error) ? undefined : () => void refetch()}
      />
    )
  }

  return (
    <form onSubmit={handleSubmit(onSubmit)} className="space-y-6">
      <PageHeader title="Instance" />
      <div className="max-w-5xl space-y-10">
        <section
          aria-labelledby="platform-settings-heading"
          className="grid min-w-0 gap-5 md:grid-cols-[minmax(0,1fr)_minmax(0,2fr)] md:gap-10"
        >
          <h2
            id="platform-settings-heading"
            className="text-base font-semibold"
          >
            Platform
          </h2>
          <div className="min-w-0 space-y-5">
            <div id="external-url" className="scroll-mt-24">
              <Field
                label="External URL"
                optional
                error={errors.external_url?.message}
                help={{
                  label: 'About the external URL',
                  content:
                    'The address of this Temps instance. Deployed apps are given it as TEMPS_API_URL and send their telemetry and error reports to it, so it must be reachable from inside a container: use this machine’s domain or LAN address, not localhost. Also used for OAuth callbacks, webhooks and external integrations.',
                }}
              >
                {(fieldProps) => (
                  <Input
                    {...fieldProps}
                    type="url"
                    placeholder="https://your-domain.com"
                    {...register('external_url', {
                      validate: (value) => {
                        if (!value) return true // optional
                        const trimmed = value.trim()
                        if (!trimmed) return true
                        if (
                          !trimmed.startsWith('http://') &&
                          !trimmed.startsWith('https://')
                        )
                          return 'Must start with http:// or https://'
                        if (trimmed.includes('#') || trimmed.includes('?'))
                          return 'Must not contain # or ? characters'
                        try {
                          new URL(trimmed)
                        } catch {
                          return 'Must be a valid URL'
                        }
                        return true
                      },
                    })}
                  />
                )}
              </Field>
              <CloudSuppliedUrlNote
                current={settings?.external_url}
                supplied={settings?.cloud?.supplied_external_url}
              />
              <ControlPlaneReachSummary />
            </div>

            <div id="public-ingress" className="scroll-mt-24">
              <Field
                label="Public ingress URL"
                optional
                error={errors.public_ingress_url?.message}
                help={{
                  label: 'About the public ingress URL',
                  content:
                    'The address third parties call back: email open and click tracking, git provider webhooks, SES delivery events, revenue webhooks and error-tracking DSNs. Set it when the console is restricted (VPN, firewall, allowlist), so only this hostname has to be public. Temps serves nothing but those callback routes on it. Use a hostname outside the preview domain, which is reserved for the names Temps generates.',
                }}
              >
                {(fieldProps) => (
                  <Input
                    {...fieldProps}
                    type="url"
                    placeholder="https://hooks.your-domain.com"
                    {...register('public_ingress_url', {
                      validate: validatePublicIngressUrl,
                    })}
                  />
                )}
              </Field>
              <PublicIngressSummary
                status={publicIngress.status}
                isPending={publicIngress.isPending}
              />
            </div>

            <div className="space-y-2">
              <Label htmlFor="preview-domain">Preview domain</Label>
              <Input
                id="preview-domain"
                type="text"
                placeholder="localho.st"
                {...register('preview_domain')}
              />
              <p className="text-sm text-muted-foreground">
                Deployments will be accessible at subdomain.
                {settings?.preview_domain || 'localho.st'}
              </p>
              <CloudSuppliedUrlNote
                current={settings?.preview_domain}
                supplied={settings?.cloud?.supplied_preview_domain}
                noun="domain"
              />
              <PreviewDomainStatus />
            </div>
            <SettingsSection
              title="Advanced networking"
              icon={ShieldCheck}
              hasError={Boolean(errors.internal_url)}
            >
              <div className="space-y-2 pt-4">
                <Label htmlFor="console-force-https">
                  Redirect console to HTTPS
                </Label>
                <Select
                  value={consoleForceHttpsValue}
                  onValueChange={(value) =>
                    setValue(
                      'console_force_https',
                      value === 'auto' ? null : value === 'always',
                      { shouldDirty: true }
                    )
                  }
                >
                  <SelectTrigger
                    id="console-force-https"
                    className="w-full sm:w-[280px]"
                  >
                    <SelectValue />
                  </SelectTrigger>
                  <SelectContent>
                    <SelectItem value="auto">
                      Automatic — once a certificate exists
                    </SelectItem>
                    <SelectItem value="always">Always redirect</SelectItem>
                    <SelectItem value="never">Never redirect</SelectItem>
                  </SelectContent>
                </Select>
                <p className="text-sm text-muted-foreground">
                  Use Always only when Temps terminates TLS. Always never
                  redirects while the installation is set to external TLS (a
                  CDN or reverse proxy terminates it), which would loop.
                </p>
                <Disclosure label="How automatic redirects work">
                  <p>
                    Automatic redirects HTTP requests only after Temps has
                    issued a certificate for the console hostname. HTTP-only
                    installations keep working.
                  </p>
                </Disclosure>
              </div>

              <div className="space-y-2 pt-4">
                <Label htmlFor="internal-url">Internal URL</Label>
                <Input
                  id="internal-url"
                  type="url"
                  placeholder="http://host.docker.internal:8080"
                  {...register('internal_url', {
                    validate: (value) => {
                      if (!value) return true // optional — falls back to default
                      const trimmed = value.trim()
                      if (!trimmed) return true
                      if (
                        !trimmed.startsWith('http://') &&
                        !trimmed.startsWith('https://')
                      )
                        return 'Must start with http:// or https://'
                      if (trimmed.includes('#') || trimmed.includes('?'))
                        return 'Must not contain # or ? characters'
                      try {
                        new URL(trimmed)
                      } catch {
                        return 'Must be a valid URL'
                      }
                      return true
                    },
                  })}
                />
                {errors.internal_url && (
                  <p className="text-sm text-destructive">
                    {errors.internal_url.message}
                  </p>
                )}
                <p className="text-sm text-muted-foreground">
                  How service containers reach the Temps API from inside the
                  Docker network (OTLP metrics ingest, agent callbacks). Leave
                  blank to use{' '}
                  <code className="font-mono text-xs">
                    http://host.docker.internal:&lt;proxy-port&gt;
                  </code>
                  .
                </p>
              </div>
            </SettingsSection>
          </div>
        </section>

        <section
          aria-labelledby="certificate-settings-heading"
          className="grid min-w-0 gap-5 md:grid-cols-[minmax(0,1fr)_minmax(0,2fr)] md:gap-10"
        >
          <h2
            id="certificate-settings-heading"
            className="text-base font-semibold"
          >
            Certificates
          </h2>
          <div className="min-w-0 space-y-5">
            <div className="space-y-2">
              <Label htmlFor="letsencrypt-email">Contact email</Label>
              <Input
                id="letsencrypt-email"
                type="email"
                placeholder="ops@your-domain.com"
                {...register('letsencrypt.email', {
                  validate: (value) => {
                    if (!value) return true // optional, but renewals will fail without it
                    const trimmed = value.trim()
                    if (!trimmed) return true
                    if (!/^[^\s@]+@[^\s@]+\.[^\s@]+$/.test(trimmed))
                      return 'Must be a valid email address'
                    return true
                  },
                })}
              />
              {errors.letsencrypt?.email && (
                <p className="text-sm text-destructive">
                  {errors.letsencrypt.email.message}
                </p>
              )}
              {!settings?.letsencrypt?.email && (
                <p className="text-sm text-amber-700 dark:text-amber-500">
                  No contact email configured — certificate issuance and
                  automatic renewal will fail until this is set.
                </p>
              )}
              <Disclosure label="How certificate provisioning works">
                <p>
                  Let&apos;s Encrypt uses this email to register the account
                  used for certificate issuance and automatic renewal.
                </p>
              </Disclosure>
            </div>

            <div className="space-y-2 pt-4">
              <Label htmlFor="letsencrypt-environment">Environment</Label>
              <Select
                value={letsencryptEnvironment}
                onValueChange={(value: 'production' | 'staging') =>
                  setValue('letsencrypt.environment', value, {
                    shouldDirty: true,
                  })
                }
              >
                <SelectTrigger id="letsencrypt-environment">
                  <SelectValue placeholder="Select environment" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="production">Production</SelectItem>
                  <SelectItem value="staging">
                    Staging (testing, avoids rate limits)
                  </SelectItem>
                </SelectContent>
              </Select>
              {letsencryptEnvironment === 'staging' && (
                <p className="text-sm text-muted-foreground">
                  Staging certificates are not trusted by browsers. Use only for
                  testing.
                </p>
              )}
            </div>

            <div className="space-y-2 pt-4">
              <Label htmlFor="letsencrypt-key-algorithm">Certificate key</Label>
              <Select
                value={certificateKeyAlgorithm}
                onValueChange={(value: CertificateKeyAlgorithm) =>
                  setValue('letsencrypt.key_algorithm', value, {
                    shouldDirty: true,
                  })
                }
              >
                <SelectTrigger id="letsencrypt-key-algorithm">
                  <SelectValue placeholder="Select key type" />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="ecdsa-p384">
                    ECDSA P-384 (recommended)
                  </SelectItem>
                  <SelectItem value="ecdsa-p256">
                    ECDSA P-256 (less CPU per connection)
                  </SelectItem>
                </SelectContent>
              </Select>
              <p className="text-sm text-muted-foreground">
                The key of certificates issued or renewed from now on.
              </p>
              <Disclosure label="When a change applies">
                <p>
                  Existing certificates keep their key until they renew.
                  On-demand certificates follow a change after Temps restarts.
                </p>
              </Disclosure>
            </div>

            <SettingsSection title="Advanced DNS settings" icon={ShieldCheck}>
              <div className="space-y-2">
                <Label htmlFor="edge-target">Edge target (for DNS sync)</Label>
                <Input
                  id="edge-target"
                  type="text"
                  placeholder="203.0.113.10 or edge.example.com"
                  {...register('edge_target')}
                />
                <p className="text-sm text-muted-foreground">
                  Public address that generated DNS records point at when a
                  managed domain opts into record sync. An IP creates A/AAAA
                  records; a hostname creates CNAME records. Leave blank to
                  disable DNS sync. The Standard vs Flat hostname layout is
                  configured per managed domain under DNS providers.
                </p>
              </div>
            </SettingsSection>
          </div>
        </section>

        <section
          id="screenshots"
          aria-labelledby="screenshot-settings-heading"
          className="grid min-w-0 gap-5 md:grid-cols-[minmax(0,1fr)_minmax(0,2fr)] md:gap-10"
        >
          <h2
            id="screenshot-settings-heading"
            className="text-base font-semibold"
          >
            Screenshots
          </h2>
          <div className="min-w-0 space-y-5">
            <div className="space-y-4">
              <div className="flex items-center justify-between">
                <div className="space-y-0.5">
                  <Label htmlFor="screenshots-enabled">
                    Enable screenshots
                  </Label>
                  <p className="text-sm text-muted-foreground">
                    Generate screenshots of deployments for previews
                  </p>
                </div>
                <Switch
                  id="screenshots-enabled"
                  checked={screenshots?.enabled}
                  onCheckedChange={(checked) =>
                    setValue('screenshots.enabled', checked, {
                      shouldDirty: true,
                    })
                  }
                />
              </div>

              {screenshots?.enabled && (
                <>
                  <div className="space-y-2">
                    <Label htmlFor="screenshot-provider">Provider</Label>
                    <Select
                      value={screenshots?.provider}
                      onValueChange={(value: 'local' | 'external') =>
                        setValue('screenshots.provider', value, {
                          shouldDirty: true,
                        })
                      }
                    >
                      <SelectTrigger id="screenshot-provider">
                        <SelectValue placeholder="Select provider" />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="local">
                          Local screenshot service
                        </SelectItem>
                        <SelectItem value="external">
                          External screenshot API
                        </SelectItem>
                      </SelectContent>
                    </Select>
                  </div>

                  {screenshots.provider === 'local' && <LocalScreenshotNote />}

                  {screenshots.provider === 'external' && (
                    <div className="space-y-2">
                      <Label htmlFor="screenshot-url">Screenshot API URL</Label>
                      <Input
                        id="screenshot-url"
                        type="url"
                        placeholder="https://screenshots.example.com/capture"
                        aria-describedby="screenshot-external-note"
                        {...register('screenshots.url')}
                      />
                      <ExternalScreenshotNote />
                    </div>
                  )}
                </>
              )}
            </div>
          </div>
        </section>

        <section
          aria-labelledby="route-table-heading"
          className="grid min-w-0 gap-5 md:grid-cols-[minmax(0,1fr)_minmax(0,2fr)] md:gap-10"
        >
          <h2 id="route-table-heading" className="text-base font-semibold">
            Route table
          </h2>
          <div className="min-w-0 space-y-4">
            <p className="text-sm text-muted-foreground">
              The proxy uses the route table to send requests to deployments and
              services. Reload it from saved configuration if traffic is
              reaching an outdated destination.
            </p>
            <Button
              type="button"
              variant="outline"
              busy={isRefreshingRoutes}
              busyLabel="Reloading…"
              onClick={async () => {
                setIsRefreshingRoutes(true)
                try {
                  const response = await client.post({
                    url: '/settings/routes/refresh',
                    security: [{ scheme: 'bearer', type: 'http' }],
                  })
                  const data = response.data as
                    { route_count: number; message: string } | undefined
                  toast.success(
                    data?.message || 'Route table refreshed successfully'
                  )
                } catch {
                  toast.error('Failed to refresh route table')
                } finally {
                  setIsRefreshingRoutes(false)
                }
              }}
            >
              {isRefreshingRoutes ? (
                <>
                  <Loader2 className="mr-2 h-4 w-4 animate-spin" />
                  Refreshing...
                </>
              ) : (
                <>
                  <RefreshCw className="mr-2 h-4 w-4" />
                  Reload route table
                </>
              )}
            </Button>
          </div>
        </section>
      </div>

      <FormErrors
        errors={{
          'External URL': errors.external_url?.message,
          'Internal URL': errors.internal_url?.message,
          'Contact email': errors.letsencrypt?.email?.message,
        }}
      />
      <SaveRow sticky dirty={isDirty} saving={isSubmitting} />
    </form>
  )
}
