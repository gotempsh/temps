// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { PageHeader, SaveRow } from '@temps-sdk/ds'
import { SettingsFormSkeleton } from '@/components/settings/SettingsFormSkeleton'
import { SettingsLoadFailure } from '@/components/settings/SettingsLoadFailure'
import { isForbiddenRead } from '@/lib/read-failure'
import {
  validateProxyRanges,
  parseProxyRanges,
} from '@/lib/trusted-proxy-ranges'
import { parseHostnames, validateHostnames } from '@/lib/hostname-list'
import { validateLoopbackJa4Header } from '@/lib/loopback-ja4-header'
import {
  DEFAULT_SESSION_LIFETIME_HOURS,
  SESSION_LIFETIME_HOURS_MAX,
  SESSION_LIFETIME_HOURS_MIN,
  describeSessionLifetime,
  parseSessionIdleMinutes,
  validateSessionIdleMinutes,
  validateSessionLifetimeHours,
} from '@/lib/session-lifetime'
import { Alert, AlertDescription, AlertTitle } from '@/components/ui/alert'
import { SettingsSection } from '@/components/ui/settings-section'
import { Checkbox } from '@/components/ui/checkbox'
import { Input } from '@/components/ui/input'
import { Switch } from '@/components/ui/switch'
import { Textarea } from '@/components/ui/textarea'
import { Label } from '@/components/ui/label'
import { AdminGateCard } from '@/components/settings/AdminGateCard'
import { AdvancedSettings } from '@/components/settings/AdvancedSettings'
import { SecondFactorSettings } from '@/components/settings/SecondFactorSettings'
import {
  SecuritySettings,
  type SecuritySettingsFormData as SecurityFormData,
} from '@/components/settings/SecuritySettings'
import { DEFAULT_RATE_LIMITING } from '@/components/settings/rate-limiting'
import { ShieldPlatformSettings } from '@/components/settings/ShieldPlatformSettings'
import { useBreadcrumbs } from '@/contexts/BreadcrumbContext'
import { usePageTitle } from '@/hooks/usePageTitle'
import { useSettingsPage, useUpdateSettings } from '@/hooks/useSettings'
import { useSensitiveActionVerification } from '@/hooks/useSensitiveActionVerification'
import { useFormBaseRevision } from '@/hooks/useFormBaseRevision'
import type { DeploymentApiAccess } from '@/api/client'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { API_ACCESS_MODES } from '@/lib/deployment-api-access'
import {
  AlertCircle,
  Clock,
  Globe,
  KeyRound,
  LockKeyhole,
  Network,
  Shield,
} from 'lucide-react'
import { useEffect } from 'react'
import { useForm, useWatch } from 'react-hook-form'
import { toast } from 'sonner'
function parseNetworkLines(text: string): string[] {
  return text
    .split(/[\n,]/)
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0)
}

export function SecurityPage() {
  const { setBreadcrumbs } = useBreadcrumbs()
  const { data: settings, isLoading, error, refetch } = useSettingsPage()

  const {
    register,
    handleSubmit,
    control,
    formState: { errors, isDirty, isSubmitting, isValid, dirtyFields },
    reset,
    setValue,
  } = useForm<SecurityFormData>({
    mode: 'onChange',
    defaultValues: {
      security_headers: {
        enabled: true,
        preset: 'moderate',
        content_security_policy: null,
        x_frame_options: 'SAMEORIGIN',
        x_content_type_options: 'nosniff',
        x_xss_protection: '1; mode=block',
        strict_transport_security: 'max-age=31536000; includeSubDomains',
        referrer_policy: 'strict-origin-when-cross-origin',
        permissions_policy: null,
      },
      rate_limiting: DEFAULT_RATE_LIMITING,
      expose_platform_identity: false,
      trust_loopback_forwarded_ip: false,
      loopback_ja4_header: '',
      trusted_private_networks_text: '',
      trusted_proxy_cidrs_text: '',
      block_unrouted_hosts: true,
      unrouted_allowed_hosts_text: '',
      default_deployment_api_access: 'full',
      session_lifetime_hours: DEFAULT_SESSION_LIFETIME_HOURS,
      require_mfa_for_all_users: false,
      require_mfa_for_admins: false,
      require_mfa_for_sensitive_actions: false,
      session_idle_minutes_text: '',
    },
  })

  // A refetch merges into unsaved edits (below); the save still sends the
  // revision those edits started from, so it cannot overwrite another
  // admin's change to the same field.
  const { baseRevision, adopt } = useFormBaseRevision(
    isDirty,
    settings?.revision
  )
  // After a refused save, "Load latest" keeps the edits (the refetch below
  // merges around them) and bases them on the settings just loaded.
  const { handleSensitiveActionError, verificationDialog } =
    useSensitiveActionVerification()
  const updateSettings = useUpdateSettings({
    baseRevision,
    handlesStepUp: true,
    onLatestLoaded: (latest) => adopt(latest.revision),
  })

  const exposePlatformIdentity = useWatch({
    control,
    name: 'expose_platform_identity',
  })
  const securityHeaders = useWatch({ control, name: 'security_headers' })
  const rateLimiting = useWatch({ control, name: 'rate_limiting' })
  const trustLoopbackForwardedIp = useWatch({
    control,
    name: 'trust_loopback_forwarded_ip',
  })
  // The settings folded under "Advanced" that this install has set.
  const advancedText = useWatch({
    control,
    name: [
      'trusted_proxy_cidrs_text',
      'loopback_ja4_header',
      'trusted_private_networks_text',
    ],
  })
  const advancedSet =
    (trustLoopbackForwardedIp ? 1 : 0) +
    advancedText.filter((value) => String(value ?? '').trim() !== '').length

  const sessionLifetimeHours = useWatch({
    control,
    name: 'session_lifetime_hours',
  })

  const blockUnroutedHosts = useWatch({
    control,
    name: 'block_unrouted_hosts',
  })

  const defaultApiAccess = useWatch({
    control,
    name: 'default_deployment_api_access',
  })

  useEffect(() => {
    setBreadcrumbs([
      { label: 'Settings', href: '/settings' },
      { label: 'Security' },
    ])
  }, [setBreadcrumbs])

  usePageTitle('Security')

  // A refetch updates only the fields the user has not touched, so unsaved
  // edits survive it; a save resets the form itself first (onSubmit).
  useEffect(() => {
    if (settings) {
      reset(
        {
          security_headers: settings.security_headers || {
            enabled: true,
            preset: 'moderate',
            content_security_policy: null,
            x_frame_options: 'SAMEORIGIN',
            x_content_type_options: 'nosniff',
            x_xss_protection: '1; mode=block',
            strict_transport_security: 'max-age=31536000; includeSubDomains',
            referrer_policy: 'strict-origin-when-cross-origin',
            permissions_policy: null,
          },
          rate_limiting: settings.rate_limiting || DEFAULT_RATE_LIMITING,
          expose_platform_identity: settings.expose_platform_identity,
          trust_loopback_forwarded_ip: settings.trust_loopback_forwarded_ip,
          loopback_ja4_header: settings.loopback_ja4_header ?? '',
          trusted_proxy_cidrs_text: (settings.trusted_proxy_cidrs ?? []).join(
            '\n'
          ),
          trusted_private_networks_text: (
            settings.trusted_private_networks ?? []
          ).join('\n'),
          default_deployment_api_access:
            settings.default_deployment_api_access ?? 'full',
          block_unrouted_hosts: settings.unrouted_hosts?.block ?? true,
          unrouted_allowed_hosts_text: (
            settings.unrouted_hosts?.allowed_hosts ?? []
          ).join('\n'),
          session_lifetime_hours:
            settings.session_lifetime_hours ?? DEFAULT_SESSION_LIFETIME_HOURS,
          require_mfa_for_all_users:
            settings.require_mfa_for_all_users ?? false,
          require_mfa_for_admins: settings.require_mfa_for_admins ?? false,
          require_mfa_for_sensitive_actions:
            settings.require_mfa_for_sensitive_actions ||
            settings.second_factor_awaits_administrator ||
            false,
          session_idle_minutes_text:
            settings.session_idle_minutes?.toString() ?? '',
        },
        { keepDirtyValues: true }
      )
    }
  }, [settings, reset])

  const onSubmit = async (data: SecurityFormData) => {
    const {
      trusted_private_networks_text,
      trusted_proxy_cidrs_text,
      loopback_ja4_header,
      block_unrouted_hosts,
      unrouted_allowed_hosts_text,
      require_mfa_for_all_users,
      require_mfa_for_admins,
      require_mfa_for_sensitive_actions,
      session_idle_minutes_text,
      ...rest
    } = data
    try {
      const saved = await updateSettings.mutateAsync({
        ...rest,
        ...(dirtyFields.trusted_proxy_cidrs_text
          ? { trusted_proxy_cidrs: parseProxyRanges(trusted_proxy_cidrs_text) }
          : {}),
        // Only when changed: the server checks the person turning a rule on.
        ...(dirtyFields.require_mfa_for_all_users
          ? { require_mfa_for_all_users }
          : {}),
        ...(dirtyFields.require_mfa_for_admins
          ? { require_mfa_for_admins }
          : {}),
        ...(dirtyFields.require_mfa_for_sensitive_actions
          ? {
              require_mfa_for_sensitive_actions,
              // Off also means that the rule no longer waits to start.
              ...(require_mfa_for_sensitive_actions
                ? {}
                : { second_factor_awaits_administrator: false }),
            }
          : {}),
        ...(dirtyFields.session_idle_minutes_text
          ? {
              session_idle_minutes: parseSessionIdleMinutes(
                session_idle_minutes_text
              ),
            }
          : {}),
        loopback_ja4_header: loopback_ja4_header.trim() || null,
        unrouted_hosts: {
          block: block_unrouted_hosts,
          allowed_hosts: parseHostnames(unrouted_allowed_hosts_text),
        },
        trusted_private_networks: parseNetworkLines(
          trusted_private_networks_text
        ),
      })
      // The server normalizes entries (bare IPs gain /32, host bits are
      // cleared). Resetting with the saved values leaves nothing dirty, so
      // the refetch's reset above then shows the stored form everywhere and
      // the textarea ends up showing what is enforced.
      reset({
        ...data,
        trusted_proxy_cidrs_text: (saved.trusted_proxy_cidrs ?? []).join('\n'),
        loopback_ja4_header: saved.loopback_ja4_header ?? '',
        trusted_private_networks_text: (
          saved.trusted_private_networks ?? []
        ).join('\n'),
        unrouted_allowed_hosts_text: (
          saved.unrouted_hosts?.allowed_hosts ?? []
        ).join('\n'),
      })
      toast.success('Security settings saved')
    } catch (error) {
      // Loosening a sign-in rule can need the second factor first. Anything
      // else useUpdateSettings already reported.
      handleSensitiveActionError(error, () => void handleSubmit(onSubmit)())
    }
  }

  if (isLoading) {
    return <SettingsFormSkeleton label="Loading security settings" />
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
    <div className="space-y-6">
      <PageHeader title="Security" />
      {/* Outside the form: the dialog submits a form of its own. */}
      {verificationDialog}
      <SettingsSection
        title="Admin access gate"
        description="Choose which hostnames and IP addresses can reach the console"
        icon={LockKeyhole}
      >
        <AdminGateCard />
      </SettingsSection>
      {/* Outside the form below: Shield settings save as they change. */}
      <SettingsSection
        id="shield"
        title="Shield"
        description="Blocklists, exploit probes and learned attackers, for every service"
        icon={Shield}
      >
        <ShieldPlatformSettings />
      </SettingsSection>
      {/* The rule a group draws above itself is dropped for the first group in
          a container, so the form draws the one between Shield and its groups. */}
      <form
        onSubmit={handleSubmit(onSubmit)}
        className="space-y-6 border-t pt-8"
      >
        <SettingsSection
          id="session-settings"
          title="Console sessions"
          description="How long a sign-in to the console lasts"
          icon={Clock}
        >
          <div className="space-y-2">
            <Label htmlFor="session-lifetime-hours">
              Session lifetime (hours)
            </Label>
            <Input
              id="session-lifetime-hours"
              type="number"
              inputMode="numeric"
              min={SESSION_LIFETIME_HOURS_MIN}
              max={SESSION_LIFETIME_HOURS_MAX}
              step={1}
              className="w-full sm:w-[160px]"
              // Not `disabled`, which would leave the field out of the form.
              readOnly={isSubmitting}
              aria-invalid={errors.session_lifetime_hours ? true : undefined}
              {...register('session_lifetime_hours', {
                valueAsNumber: true,
                validate: validateSessionLifetimeHours,
              })}
            />
            {errors.session_lifetime_hours ? (
              <p className="text-xs text-destructive">
                {errors.session_lifetime_hours.message}
              </p>
            ) : (
              <p className="text-sm text-muted-foreground">
                New sign-ins last{' '}
                {describeSessionLifetime(sessionLifetimeHours) || '…'}. Sessions
                already open keep the expiry they were issued with.
              </p>
            )}
          </div>
          <div className="space-y-2">
            <Label htmlFor="session-idle-minutes">
              Sign out when unused for (minutes)
            </Label>
            <Input
              id="session-idle-minutes"
              inputMode="numeric"
              placeholder="No limit"
              className="w-full sm:w-[160px]"
              readOnly={isSubmitting}
              aria-invalid={errors.session_idle_minutes_text ? true : undefined}
              {...register('session_idle_minutes_text', {
                validate: validateSessionIdleMinutes,
              })}
            />
            {errors.session_idle_minutes_text ? (
              <p className="text-xs text-destructive">
                {errors.session_idle_minutes_text.message}
              </p>
            ) : (
              <p className="text-sm text-muted-foreground">
                Applies to every open session, and ends access to addresses for
                signed-in people with it. A page left open does not count as
                use.
              </p>
            )}
          </div>
        </SettingsSection>
        <SecondFactorSettings
          control={control}
          setValue={setValue}
          saving={isSubmitting}
          awaitsAdministrator={
            settings?.second_factor_awaits_administrator ?? false
          }
        />
        <SettingsSection
          id="setting-response-branding"
          title="Response privacy"
          icon={Shield}
        >
          <div className="flex items-center justify-between gap-4">
            <Label htmlFor="expose-platform-identity">
              Show Temps branding in responses
            </Label>
            <Switch
              id="expose-platform-identity"
              checked={exposePlatformIdentity}
              onCheckedChange={(checked) =>
                setValue('expose_platform_identity', checked, {
                  shouldDirty: true,
                })
              }
            />
          </div>
          <p className="text-sm text-muted-foreground">
            When off, omits proxy-added branding, keeping required protocol
            names and license notices. Existing policies for application headers
            still apply.
          </p>
        </SettingsSection>
        <SettingsSection
          id="deployment-api-access"
          title="App access to the Temps API"
          description="What the apps of a new project may do until the project chooses"
          icon={KeyRound}
        >
          <Label htmlFor="default-deployment-api-access">New projects</Label>
          <Select
            value={defaultApiAccess}
            disabled={isSubmitting}
            onValueChange={(value) =>
              setValue(
                'default_deployment_api_access',
                value as DeploymentApiAccess,
                { shouldDirty: true }
              )
            }
          >
            <SelectTrigger
              id="default-deployment-api-access"
              className="w-full sm:w-80"
            >
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              {API_ACCESS_MODES.map((mode) => (
                <SelectItem key={mode.value} value={mode.value}>
                  {mode.label}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
          <p className="text-sm text-muted-foreground">
            Existing projects keep what they have.
          </p>
        </SettingsSection>
        <SettingsSection
          id="unrouted-hosts"
          title="Unused app hostnames"
          description="What a hostname under your app domain answers when no app uses it"
          icon={Globe}
        >
          <div className="space-y-3">
            <div className="flex items-center gap-2">
              <Checkbox
                id="block-unrouted-hosts"
                checked={blockUnroutedHosts}
                disabled={isSubmitting}
                onCheckedChange={(checked) =>
                  setValue('block_unrouted_hosts', checked === true, {
                    shouldDirty: true,
                  })
                }
              />
              <Label htmlFor="block-unrouted-hosts">
                Answer 404 on unused app hostnames
              </Label>
            </div>
            <p className="text-sm text-muted-foreground">
              When off, every unused hostname under{' '}
              {settings?.preview_domain ? (
                <code>{settings.preview_domain.replace(/^\*\./, '')}</code>
              ) : (
                'your app domain'
              )}{' '}
              shows the Temps console. The 404 starts once the external URL is
              set. The console, internal and public callback URLs and the admin
              gate&apos;s allowed hosts always reach Temps.
            </p>
            <Label htmlFor="unrouted-allowed-hosts">Allowed hostnames</Label>
            <Textarea
              id="unrouted-allowed-hosts"
              rows={3}
              className="font-mono text-sm"
              placeholder="temps-workers.apps.example.com"
              // Not `disabled`, which would leave the field out of the form.
              readOnly={isSubmitting}
              aria-invalid={
                errors.unrouted_allowed_hosts_text ? true : undefined
              }
              aria-describedby={
                errors.unrouted_allowed_hosts_text
                  ? 'unrouted-allowed-hosts-error'
                  : undefined
              }
              {...register('unrouted_allowed_hosts_text', {
                validate: validateHostnames,
              })}
            />
            {errors.unrouted_allowed_hosts_text && (
              <p
                id="unrouted-allowed-hosts-error"
                className="text-xs text-destructive"
              >
                {errors.unrouted_allowed_hosts_text.message}
              </p>
            )}
            <p className="text-sm text-muted-foreground">
              One hostname per line. Add any other name your workers or tools
              use to reach Temps, or they get a 404. Changes apply within a few
              seconds.
            </p>
          </div>
        </SettingsSection>
        {/* What sits in front of the proxy and which private addresses
            Temps may call: set on few installs, so folded until one is. */}
        <AdvancedSettings
          summary="Proxy client IP, trusted private networks"
          set={advancedSet}
          open={Boolean(
            errors.trusted_proxy_cidrs_text ||
            errors.loopback_ja4_header ||
            errors.trusted_private_networks_text
          )}
        >
          <SettingsSection
            title="Proxy client IP"
            description="Choose when Temps trusts forwarding headers from a local reverse proxy"
            icon={LockKeyhole}
          >
            <div className="space-y-3">
              <div className="flex items-center justify-between gap-4">
                <Label htmlFor="trust-loopback-forwarded-ip">
                  Trust forwarded client IP from loopback
                </Label>
                <Switch
                  id="trust-loopback-forwarded-ip"
                  checked={trustLoopbackForwardedIp}
                  onCheckedChange={(checked) =>
                    setValue('trust_loopback_forwarded_ip', checked, {
                      shouldDirty: true,
                    })
                  }
                />
              </div>
              <p className="text-sm text-muted-foreground">
                Enable only when your reverse proxy connects to Temps over
                loopback and overwrites X-Real-IP and either overwrites
                X-Forwarded-For with the actual client address or appends it as
                the final entry. Otherwise, clients may spoof their IP in
                analytics and IP-based controls. Changes reach proxy processes
                within a few seconds.
              </p>
              <div
                id="setting-trusted-proxy-cidrs"
                className="space-y-3 scroll-mt-24"
              >
                <Label htmlFor="trusted-proxy-cidrs">
                  Trusted proxy addresses and CIDRs
                </Label>
                <Textarea
                  id="trusted-proxy-cidrs"
                  placeholder={'10.20.0.0/16\n2001:db8:1::/48'}
                  className="font-mono text-sm"
                  aria-invalid={
                    errors.trusted_proxy_cidrs_text ? true : undefined
                  }
                  aria-describedby={
                    errors.trusted_proxy_cidrs_text
                      ? 'trusted-proxy-error'
                      : undefined
                  }
                  {...register('trusted_proxy_cidrs_text', {
                    validate: validateProxyRanges,
                  })}
                />
                {errors.trusted_proxy_cidrs_text && (
                  <p
                    id="trusted-proxy-error"
                    className="text-xs text-destructive"
                  >
                    {errors.trusted_proxy_cidrs_text.message}
                  </p>
                )}
                <p className="text-sm text-muted-foreground">
                  One address or range per line, up to 64. Leave empty when
                  clients connect directly. Only list proxies you operate and
                  configure to append or overwrite X-Forwarded-For. Temps walks
                  trusted hops from right to left and ignores addresses before
                  the first untrusted hop. Changes are audited and reach every
                  process within a few seconds.
                </p>
              </div>
              <Label htmlFor="loopback-ja4-header">
                JA4 fingerprint header (optional)
              </Label>
              <Input
                id="loopback-ja4-header"
                className="font-mono text-sm"
                placeholder="x-ja4"
                aria-invalid={errors.loopback_ja4_header ? true : undefined}
                {...register('loopback_ja4_header', {
                  validate: validateLoopbackJa4Header,
                })}
              />
              {errors.loopback_ja4_header && (
                <p className="text-xs text-destructive">
                  {errors.loopback_ja4_header.message}
                </p>
              )}
              <p className="text-sm text-muted-foreground">
                Your reverse proxy ends TLS, so Temps cannot fingerprint the
                visitor itself. If the proxy computes the visitor&apos;s JA4 and
                overwrites a header with it, name that header here; the name
                must contain &quot;ja4&quot;. Temps reads it only from the
                trusted loopback proxy and removes it before requests reach your
                apps.
              </p>
            </div>
          </SettingsSection>
          <SettingsSection
            id="trusted-private-network-settings"
            title="Trusted private networks"
            description="Let webhooks, notifications, uptime checks, AI providers, self-hosted git, OIDC and importers reach services on your private network"
            icon={Network}
          >
            <div className="space-y-3">
              <Label htmlFor="trusted-private-networks">
                Networks (one CIDR or IP address per line)
              </Label>
              <Textarea
                id="trusted-private-networks"
                rows={4}
                className="font-mono text-sm"
                placeholder={'192.168.1.20\n10.0.0.5/32\nfd12::5/128'}
                {...register('trusted_private_networks_text')}
              />
              <p className="text-sm text-muted-foreground">
                By default Temps refuses to send requests to private, loopback
                and CGNAT addresses so a project member cannot use a webhook URL
                to probe your internal network. List the networks that host
                services you want to reach, such as an internal webhook
                receiver, a model server or a Git server. Only private ranges
                are accepted (10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16,
                127.0.0.0/8, 100.64.0.0/10, fc00::/7, ::1). Cloud metadata
                endpoints stay blocked.
              </p>
              <p className="text-sm text-muted-foreground">
                This list applies to every outbound feature at once. Prefer
                single-address entries (a bare IP, <code>/32</code> or{' '}
                <code>/128</code>) over whole subnets. To reach just one
                self-hosted AI model server, trust its address on its AI
                provider key instead (AI Gateway → Self-hosted provider → “Trust
                this private address for this key only”); that does not widen
                this list.
              </p>
              <Alert>
                <AlertCircle className="h-4 w-4" />
                <AlertTitle>
                  Everyone who can configure a URL gains access
                </AlertTitle>
                <AlertDescription>
                  Any project member who can create a webhook, uptime check or
                  AI provider can make Temps send requests into these networks.
                  Keep them narrow, and avoid trusting the network your Temps
                  database or Docker API listens on. Loopback (127.0.0.0/8)
                  reaches the Temps host itself. Changes are audit-logged and
                  reach every Temps process within a few seconds.
                </AlertDescription>
              </Alert>
            </div>
          </SettingsSection>
        </AdvancedSettings>
        <SecuritySettings
          control={control}
          register={register}
          setValue={setValue}
          securityHeaders={securityHeaders}
          rateLimiting={rateLimiting}
        />
        <SaveRow
          sticky
          dirty={isDirty}
          saving={isSubmitting}
          disabled={!isValid}
        />
      </form>
    </div>
  )
}
