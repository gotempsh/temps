// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getSettings, updateSettings } from '@/api/client'
import { errorWithStatus } from '@/lib/http-error-status'
import { isStepUpRequired } from '@/lib/sensitiveActionProblem'
import { isStaleRevision, STALE_REVISION_MESSAGE } from '@/lib/stale-revision'
import type {
  AppSettings,
  AppSettingsResponse,
  LetsEncryptSettings,
  ScreenshotSettings,
  UnroutedHostSettings,
} from '@/api/client/types.gen'

/**
 * Platform Settings API Service
 *
 * This service handles all platform configuration settings.
 * Uses the actual backend API endpoints.
 */

// Security settings types (matching backend)
export interface SecurityHeadersSettings {
  enabled: boolean
  preset: string
  content_security_policy: string | null
  x_frame_options: string
  x_content_type_options: string
  x_xss_protection: string
  strict_transport_security: string
  referrer_policy: string
  permissions_policy: string | null
}

export interface RateLimitSettings {
  enabled: boolean
  max_requests_per_minute: number
  max_requests_per_hour: number
  whitelist_ips: string[]
  blacklist_ips: string[]
}

export interface DiskSpaceAlertSettings {
  enabled: boolean
  threshold_percent: number
  check_interval_seconds: number
  monitor_path: string | null
}

/// Control-plane build resource limits. Mirrors the Rust
/// `BuildLimitsSettings` struct. `cpu_limit_cores = 0` or `memory_limit_mb
/// = 0` means "fall back to the legacy 50%-of-host heuristic" so admins
/// can enable concurrency without committing to specific resource caps.
/// `build_cache_max_gb = 0` disables the build cache size cap.
export interface BuildLimitsSettings {
  max_concurrent: number
  cpu_limit_cores: number
  memory_limit_mb: number
  build_cache_max_gb: number
  build_cache_max_unused_days: number
}

/// Per-provider config as returned by GET /api/settings. The `credentials_encrypted`
/// blob is never sent over the wire — the server replaces it with a boolean
/// `credential_saved` so we never ship ciphertext to the browser. On PUT the
/// server preserves stored credentials when the incoming provider entry
/// doesn't include a fresh one.
export interface ProviderConfigMasked {
  auth_type: string
  credential_saved: boolean
  default_model: string | null
  extra: unknown
}

export interface AgentSandboxSettings {
  default_provider: string
  providers?: Record<string, ProviderConfigMasked>
  /// True if a legacy top-level credential is stored. The ciphertext itself
  /// is never returned.
  api_key_saved?: boolean
  /// @deprecated Per-provider auth lives in `providers[id].auth_type` now.
  auth_type?: string
  /// @deprecated Per-provider model lives in `providers[id].default_model` now.
  default_model?: string
  enabled: boolean
  runtime: string
  custom_image: string
  cpu_limit: number
  memory_limit_mb: number
  network_mode: string
  sandbox_backend?: string
  /// Operator ceilings for `POST /sandboxes`; `null` = the built-in ceiling
  /// (`max_sandboxes_per_user`: no cap).
  max_cpu_limit?: number | null
  max_memory_limit_mb?: number | null
  max_pids_limit?: number | null
  max_sandboxes_per_user?: number | null
  /// Days a stopped ephemeral sandbox is kept before it is destroyed;
  /// `null` = the default (7), `0` = keep stopped sandboxes forever.
  stopped_sandbox_retention_days?: number | null
}

export interface PreviewGatewaySettings {
  image: string
  host_port: number
  auto_upgrade: boolean
  shared_secret_set: boolean
}

export interface MultiNodeSettings {
  has_join_token: boolean
  private_address: string | null
}

export interface AiConfigSettings {
  config_repo: string
  config_repo_branch: string
  /** Config repositories projects may name besides their own. */
  config_repo_allowlist?: string[]
}

export type MetricsStoreKind = 'timescale_db' | 'click_house'

export interface MonitoringSettings {
  enabled: boolean
  store: MetricsStoreKind
  /** How often the MetricsScraper collects data, in seconds. Min 15. */
  scrape_interval_secs: number
  /** Days of raw (30s resolution) data to keep. Min 1, max 30. */
  retention_raw_days: number
  /** Days of hourly-aggregate data to keep. Min 7, max 365. */
  retention_hourly_days: number
  /** Years of daily-aggregate data to keep. */
  retention_daily_years: number
  /**
   * True when a ClickHouse DSN is stored. The GET response masks the DSN
   * itself (it may embed credentials), so reads only expose this boolean.
   */
  clickhouse_url_set: boolean
  /**
   * ClickHouse DSN — only sent on writes when configuring ClickHouse. Never
   * returned by the GET response (see `clickhouse_url_set`). The server
   * preserves the stored DSN when this is omitted on an update.
   */
  clickhouse_url?: string | null
}

export interface ObservabilityCompressionSettings {
  /** Compress immutable proxy-log chunks after this many hours. */
  proxy_logs_after_hours: number
  /** Compress immutable OpenTelemetry span chunks after this many hours. */
  otel_spans_after_hours: number
}

/**
 * Collected container-log budgets (ADR-046). Mirrors the Rust
 * `ContainerLogSettings`; the Docker `--log-opt` rotation fields are
 * round-tripped untouched from the server response.
 */
export interface ContainerLogSettings {
  max_size: string
  max_file: number
  service_max_size: string
  service_max_file: number
  /** Disk budget (MiB) for the read cache of chunk blocks/indexes/blooms. */
  cache_mb: number
  /** Per-container cap (MiB) on unsealed lines held before sealing a chunk. */
  head_buffer_mb: number
  /**
   * Per-container ingestion budget in lines per second (10 s burst). Lines
   * over it are dropped and the gap is noted in the container's logs.
   * `0` disables the limit.
   */
  ingest_lines_per_sec: number
  /** Per-container ingestion budget in KiB per second. `0` disables it. */
  ingest_kib_per_sec: number
}

export interface ObservabilityRetentionSettings {
  /** Raw proxy request-log retention in days. */
  proxy_logs_days: number
  /** OpenTelemetry span/trace retention in days. */
  otel_spans_days: number
  /** OpenTelemetry log-event retention in days. */
  otel_logs_days: number
  /** OpenTelemetry metric-point retention in days. */
  otel_metrics_days: number
  /** Collected container log retention in days (chunks, manifest, line index). */
  container_logs_days: number
}

/**
 * How long analytics data and the identifiers attached to it are kept.
 *
 * `events_days` always has a window (the console cannot switch it off); the
 * other three are `null` for "keep", which is the explicit way to opt out of a
 * cleanup. The server rejects out-of-range values with a 400 naming the field.
 */
export interface AnalyticsRetentionSettings {
  /** Page views and custom events, in days (1–3650). */
  events_days: number
  /** Error-tracking events, in days; null keeps them. */
  error_events_days: number | null
  /** Visitors not seen for this many days are deleted; null keeps them. */
  visitor_days: number | null
  /**
   * Stored IP addresses nothing references any more are deleted after this
   * many days; null keeps them.
   */
  unreferenced_ip_days: number | null
}

/**
 * Geolocation database settings.
 *
 * Mirrors the Rust `GeoSettingsMasked` response / `GeoSettings` request. The
 * MaxMind license key is stored encrypted and never returned: reads expose
 * only `maxmind_license_key_saved`, and writes send `maxmind_license_key`
 * (blank preserves the stored key) or `clear_maxmind_license_key` to remove
 * it — the same convention as the email-provider credential fields.
 *
 * `refresh_interval_hours` / `stale_lookup_days` are nullable because `null`
 * means "use the server default"; `effective_*` report the value actually
 * applied, so the UI never has to duplicate the defaults.
 */
export interface GeoSettings {
  refresh_interval_hours: number | null
  stale_lookup_days: number | null
  effective_refresh_interval_hours: number
  effective_stale_lookup_days: number
  maxmind_license_key_saved: boolean
  last_refreshed_at: string | null
  source: string | null
  last_check_at: string | null
  last_check_status: string | null
  last_error: string | null
  /** Write-only: a new plaintext key. Blank/omitted preserves the stored one. */
  maxmind_license_key?: string | null
  /** Write-only: remove the stored key and fall back to the bundled source. */
  clear_maxmind_license_key?: boolean
}

/** Per-managed-domain hostname layout (configured under DNS providers, not here). */
export type PublicHostnameStrategy = 'standard' | 'flat'

// Re-export the types from the API for consistency
export interface PlatformSettings extends AppSettingsResponse {
  external_url: string | null
  internal_url: string | null
  /** Base URL handed to third parties that call back (ADR-051); null = use external_url. */
  public_ingress_url?: string | null
  letsencrypt: LetsEncryptSettings
  preview_domain: string
  /** What an unused hostname under the preview domain answers. */
  unrouted_hosts: UnroutedHostSettings
  /** Public address synced DNS records point at (IP → A/AAAA, else CNAME). */
  edge_target?: string | null
  cloudflare_new_projects: boolean
  bunny_new_projects: boolean
  screenshots: ScreenshotSettings
  security_headers: SecurityHeadersSettings
  rate_limiting: RateLimitSettings
  /** Omit platform branding from proxy responses. */
  expose_platform_identity: boolean
  /** Database-backed proxy forwarded-IP trust opt-in. */
  trust_loopback_forwarded_ip: boolean
  trusted_proxy_cidrs: string[]
  /** Header a trusted loopback proxy sends the visitor's JA4 in; null = none. */
  loopback_ja4_header?: string | null
  disk_space_alert: DiskSpaceAlertSettings
  ai_config: AiConfigSettings
  insecure_tls: boolean
  /** Private networks user-configured outbound requests may reach. */
  trusted_private_networks: string[]
  build_limits: BuildLimitsSettings
  /** Enabled, running services included in the metrics scrape cycle. */
  monitored_services_count: number | null
  observability_compression: ObservabilityCompressionSettings
  observability_retention: ObservabilityRetentionSettings
  analytics_retention: AnalyticsRetentionSettings
  container_logs: ContainerLogSettings
  /** Geolocation refresh policy, with the MaxMind key masked to a boolean. */
  geo: GeoSettings
  /** Effective backend for proxy logs and OTel spans. */
  effective_observability_store: MetricsStoreKind
  /** Set to true by `temps setup` once initial configuration has been applied.
   * The web onboarding wizard checks this and skips itself when true. */
  setup_complete: boolean
}

/**
 * Get platform settings.
 *
 * The server is the single source of truth — every field on `AppSettings`
 * (including `agent_sandbox`, `ai_config`, security headers, etc.) is
 * populated server-side via `AppSettings::default()` when the row is
 * created. This client used to re-default each field when missing, which
 * masked real backend bugs (e.g. the user activating Codex but the UI
 * silently rendering `claude_cli` because some unrelated field was null).
 *
 * Errors propagate to the caller so TanStack Query can surface a real
 * error state instead of substituting hardcoded defaults.
 */
export async function getPlatformSettings(): Promise<PlatformSettings> {
  const response = await getSettings()

  if (!response.data) {
    // Keep the HTTP status and the server's reason: a refused read must not
    // look like an empty answer, nor be retried as one.
    const detail = (response.error as { detail?: unknown } | undefined)?.detail
    throw errorWithStatus(
      typeof detail === 'string' && detail
        ? detail
        : 'Settings endpoint returned no data',
      response.error
    )
  }

  // OpenAPI represents Rust `Option<T>` response fields as optional, while the
  // settings handler serializes this complete response object on every read.
  return response.data as PlatformSettings
}

/**
 * Update platform settings. Reads the current full settings from the server,
 * merges the partial update on top, validates, and persists. No localStorage —
 * always round-trip through the server so we never write stale cached data.
 *
 * `expectedRevision` is the revision the caller's form was rendered from:
 * when someone else saved since, the server refuses the save with 409
 * (#2081) and this throws an error `isStaleRevision` recognizes. Without
 * one, the revision of the read just above is used.
 */
export async function updatePlatformSettings(
  settings: Partial<PlatformSettings>,
  options: { expectedRevision?: string } = {}
): Promise<PlatformSettings> {
  const current = await getPlatformSettings()
  const updated = { ...current, ...settings }

  validateSettings(updated)

  const body = {
    ...buildPlatformSettingsUpdateBody(updated, settings),
    expected_revision: options.expectedRevision ?? current.revision ?? null,
  }
  const result = await updateSettings({ body })
  if (result.error && isStaleRevision(result.error)) {
    throw Object.assign(new Error(STALE_REVISION_MESSAGE), {
      status: 409,
      current_revision: (result.error as { current_revision: string })
        .current_revision,
    })
  }
  if (result.error) {
    // The generated client resolves (rather than throws) on non-2xx
    // responses, so a failed save must be surfaced explicitly here —
    // otherwise the caller sees a resolved promise and reports "saved"
    // for a change that was actually rejected (e.g. a validation error).
    const detail =
      (result.error as { detail?: string })?.detail || 'Failed to save settings'
    // Kept whole, so the page can ask for the second factor and save again.
    if (isStepUpRequired(result.error)) {
      throw Object.assign(new Error(detail), result.error)
    }
    throw new Error(detail)
  }

  // The PUT endpoint returns only an ack message, so we hand back our merged
  // view, which `useUpdateSettings` places directly into the React Query
  // cache. `geo.maxmind_license_key` is write-only plaintext the caller may
  // have just submitted -- it must never sit in client-side cache, even
  // briefly before the invalidating refetch lands. Strip both write-only geo
  // fields; `maxmind_license_key_saved` (already on `updated.geo`) is what
  // the UI actually reads back.
  // The saved revision, so the next save from the same page is not refused.
  const saved = {
    ...updated,
    revision: result.data?.revision ?? current.revision,
  }
  if (saved.geo) {
    const {
      maxmind_license_key: _key,
      clear_maxmind_license_key: _clear,
      ...maskedGeo
    } = saved.geo
    return { ...saved, geo: maskedGeo as GeoSettings }
  }
  return saved
}

export function buildPlatformSettingsUpdateBody(
  updated: PlatformSettings,
  changed: Partial<PlatformSettings> = updated
): AppSettings & Pick<PlatformSettings, 'expose_platform_identity'> {
  const body: AppSettings & Pick<PlatformSettings, 'expose_platform_identity'> =
    {
      dns_provider: updated.dns_provider,
      external_url: updated.external_url,
      internal_url: updated.internal_url,
      // Sent explicitly so clearing the field (null) reaches the server; an
      // omitted key would keep the stored value.
      public_ingress_url: updated.public_ingress_url ?? null,
      letsencrypt: updated.letsencrypt,
      preview_domain: updated.preview_domain,
      unrouted_hosts: updated.unrouted_hosts,
      edge_target: updated.edge_target,
      cloudflare_new_projects: updated.cloudflare_new_projects,
      bunny_new_projects: updated.bunny_new_projects,
      // Same `#[serde(default)]` reasoning as self_update/cluster_dns below:
      // omitting this would silently reset the console's HTTPS policy back to
      // "automatic" whenever any other settings page is saved.
      console_force_https: updated.console_force_https,
      screenshots: updated.screenshots,
      security_headers: updated.security_headers,
      rate_limiting: updated.rate_limiting,
      expose_platform_identity: updated.expose_platform_identity,
      trust_loopback_forwarded_ip: updated.trust_loopback_forwarded_ip,
      trusted_proxy_cidrs: changed.trusted_proxy_cidrs,
      loopback_ja4_header: updated.loopback_ja4_header ?? null,
      // Edited on the Security page; the server also preserves an omitted
      // value, but the page's own save must carry it to take effect.
      trusted_private_networks: updated.trusted_private_networks,
      // The settings endpoint replaces the full AppSettings document. Omitting
      // this field makes serde restore DockerRegistrySettings::default(), so a
      // successful save immediately clears the registry configuration.
      docker_registry: updated.docker_registry,
      // Same reasoning: omitting this would silently clear the configured
      // registry-mirror prefix on every unrelated settings save.
      registry_mirror_prefix: updated.registry_mirror_prefix,
      disk_space_alert: updated.disk_space_alert,
      // The response replaces encrypted provider credentials with masked status
      // fields. The server restores those omitted secrets from storage on PUT.
      agent_sandbox:
        updated.agent_sandbox as unknown as AppSettings['agent_sandbox'],
      ai_config: updated.ai_config,
      build_limits: updated.build_limits,
      ai_chat_limits: updated.ai_chat_limits,
      ai_workspace_file_limits: updated.ai_workspace_file_limits,
      request_timeouts: updated.request_timeouts,
      // Same `#[serde(default)]` reasoning as self_update/cluster_dns below:
      // omitting these would silently reset the operator's connection cap and
      // override ceilings to "unlimited" on every unrelated settings save.
      connection_limits: updated.connection_limits,
      tenant_resource_ceilings: updated.tenant_resource_ceilings,
      monitoring: updated.monitoring,
      observability_compression: updated.observability_compression,
      observability_retention: updated.observability_retention,
      // Same reasoning: omitting this would reset the analytics windows -- and
      // turn a configured "keep" (null) back into a default cleanup window.
      analytics_retention: updated.analytics_retention,
      // Same reasoning: omitting this would reset Docker log rotation and the
      // collected-log cache/head budgets to defaults on every unrelated save.
      container_logs: updated.container_logs,
      // Same `#[serde(default)]` reasoning as the blocks below: omitting this
      // would reset the geolocation refresh interval and staleness window to
      // their defaults on every unrelated settings save. The server preserves
      // the stored license key when `maxmind_license_key` is blank, and restores
      // the read-only metadata fields this round-trips.
      geo: updated.geo,
      // Must be sent on every save: the server deserializes `AppSettings` with
      // `#[serde(default)]`, so omitting this field would silently re-enable
      // console updates whenever any other settings page is saved.
      self_update: updated.self_update,
      // Same reasoning: omitting this would silently reset cluster DNS back to
      // disabled on every unrelated settings save.
      cluster_dns: updated.cluster_dns,
      // Same reasoning, and the one block with real money attached: omitting
      // this would reset the Cloud destination and outbox ceiling (ADR-041) and
      // both bulk-activation spend guards (ADR-042) to their build-time defaults
      // on every unrelated settings save. `updated` is the server's own GET
      // response merged with the caller's patch, so this is the stored `cloud`
      // block round-tripped, not form state — there is no UI control for these
      // fields yet, and this send path must not depend on one appearing.
      // The server also preserves unsent `cloud` fields, but a client that knows
      // the values should not rely on that.
      cloud: updated.cloud,
      // Same reasoning: omitting this would silently disable the MCP server on
      // every unrelated settings save.
      mcp_server: updated.mcp_server,
      // The server preserves an omitted block (#1171), but the On-demand TLS
      // page edits it through this builder, so it must be sent for a save
      // there to take effect.
      on_demand_tls: updated.on_demand_tls,
      // Sent only by the save that edits it: the server keeps an omitted
      // block, so another page's save never rewrites the spool caps.
      error_ingest: changed.error_ingest,
      // Sent only by the Security page's save, which edits it; the server
      // keeps an omitted value, so another page never rewrites the lifetime.
      session_lifetime_hours: changed.session_lifetime_hours,
      // Sent only when the Security page changes them: turning one on is
      // checked against the person doing it.
      require_mfa_for_all_users: changed.require_mfa_for_all_users,
      require_mfa_for_admins: changed.require_mfa_for_admins,
      require_mfa_for_sensitive_actions:
        changed.require_mfa_for_sensitive_actions,
      second_factor_awaits_administrator:
        changed.second_factor_awaits_administrator,
      session_idle_minutes: changed.session_idle_minutes,
      default_deployment_api_access: changed.default_deployment_api_access,
    }
  return body
}

/**
 * Validate platform settings
 * @param settings - Settings to validate
 * @throws Error if settings are invalid
 */
function validateSettings(settings: PlatformSettings): void {
  if (settings.cloudflare_new_projects && settings.bunny_new_projects) {
    throw new Error('Choose Cloudflare or Bunny for new projects, not both')
  }
  // Validate external URL format
  if (settings.external_url && !isValidUrl(settings.external_url)) {
    throw new Error('Invalid external URL format')
  }

  // Validate preview domain format
  if (!settings.preview_domain || settings.preview_domain.length < 3) {
    throw new Error('Preview domain must be at least 3 characters')
  }

  // Validate Cloudflare API key if provider is cloudflare
  if (
    settings.dns_provider?.provider === 'cloudflare' &&
    !settings.dns_provider.cloudflare_api_key
  ) {
    throw new Error(
      'Cloudflare API key is required when using Cloudflare DNS provider'
    )
  }

  // Validate Let's Encrypt email
  if (
    settings.letsencrypt?.email &&
    !isValidEmail(settings.letsencrypt.email)
  ) {
    throw new Error("Invalid Let's Encrypt email format")
  }

  // Validate screenshot URL if external provider
  if (
    settings.screenshots?.enabled &&
    settings.screenshots.provider === 'external' &&
    (!settings.screenshots.url || !isValidUrl(settings.screenshots.url))
  ) {
    throw new Error(
      'Valid screenshot API URL is required when using external provider'
    )
  }
}

/**
 * Validate URL format
 * @param url - URL to validate
 * @returns boolean
 */
function isValidUrl(url: string): boolean {
  try {
    new URL(url)
    return true
  } catch {
    return false
  }
}

/**
 * Validate email format
 * @param email - Email to validate
 * @returns boolean
 */
function isValidEmail(email: string): boolean {
  const emailRegex = /^[^\s@]+@[^\s@]+\.[^\s@]+$/
  return emailRegex.test(email)
}

// Export individual setting getters for convenience
export async function getDnsProvider(): Promise<
  PlatformSettings['dns_provider']
> {
  const settings = await getPlatformSettings()
  return settings.dns_provider
}

export async function getExternalUrl(): Promise<string | null> {
  const settings = await getPlatformSettings()
  return settings.external_url
}

export async function getLetsEncryptConfig(): Promise<
  PlatformSettings['letsencrypt']
> {
  const settings = await getPlatformSettings()
  return settings.letsencrypt
}

export async function getPreviewDomain(): Promise<string> {
  const settings = await getPlatformSettings()
  return settings.preview_domain
}

export async function getScreenshotsConfig(): Promise<
  PlatformSettings['screenshots']
> {
  const settings = await getPlatformSettings()
  return settings.screenshots
}
