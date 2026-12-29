// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { buildPlatformSettingsUpdateBody } from './platformSettings'
import type { PlatformSettings } from './platformSettings'

describe('buildPlatformSettingsUpdateBody', () => {
  test('round-trips both platform identity choices', () => {
    for (const expose_platform_identity of [true, false]) {
      const body = buildPlatformSettingsUpdateBody({
        expose_platform_identity,
      } as PlatformSettings)
      expect(body.expose_platform_identity).toBe(expose_platform_identity)
    }
  })

  test('round-trips the admin proxy trust setting on unrelated saves', () => {
    const body = buildPlatformSettingsUpdateBody({
      trust_loopback_forwarded_ip: true,
    } as PlatformSettings)

    expect(body.trust_loopback_forwarded_ip).toBe(true)
  })

  test('only sends proxy CIDRs when explicitly changed, including clearing', () => {
    const stored = { trusted_proxy_cidrs: ['10.20.0.0/16'] } as PlatformSettings
    expect(
      buildPlatformSettingsUpdateBody(stored, {}).trusted_proxy_cidrs
    ).toBeUndefined()
    expect(
      buildPlatformSettingsUpdateBody(stored, { trusted_proxy_cidrs: [] })
        .trusted_proxy_cidrs
    ).toEqual([])
    expect(buildPlatformSettingsUpdateBody(stored).trusted_proxy_cidrs).toEqual(
      ['10.20.0.0/16']
    )
  })

  test('round-trips the unrouted host setting on unrelated saves', () => {
    const unrouted_hosts = {
      block: false,
      allowed_hosts: ['workers.apps.example.com'],
    }
    const body = buildPlatformSettingsUpdateBody({
      unrouted_hosts,
    } as PlatformSettings)

    expect(body.unrouted_hosts).toEqual(unrouted_hosts)
  })

  test('round-trips the loopback JA4 header on unrelated saves', () => {
    const body = buildPlatformSettingsUpdateBody({
      loopback_ja4_header: 'x-ja4',
    } as PlatformSettings)

    expect(body.loopback_ja4_header).toBe('x-ja4')
  })

  test('sends the trusted private networks the Security page edits', () => {
    const body = buildPlatformSettingsUpdateBody({
      trusted_private_networks: ['10.0.0.0/8', 'fd12:3456::/48'],
    } as PlatformSettings)

    expect(body.trusted_private_networks).toEqual([
      '10.0.0.0/8',
      'fd12:3456::/48',
    ])
  })

  test('includes Docker registry configuration in the settings request', () => {
    const dockerRegistry = {
      enabled: true,
      registry_url: 'https://registry.example.test',
      username: 'registry-user',
      password: 'registry-token',
      tls_verify: true,
      ca_certificate: null,
    }

    const body = buildPlatformSettingsUpdateBody({
      docker_registry: dockerRegistry,
    } as PlatformSettings)

    expect(body.docker_registry).toEqual(dockerRegistry)
  })

  // The server replaces the whole AppSettings document and deserializes it with
  // `#[serde(default)]`, so a `cloud` block we never send reads as one reset to
  // its defaults. Omitting it used to wipe the operator's Cloud destination and
  // outbox ceiling (ADR-041) and both bulk-activation spend guards (ADR-042)
  // whenever any unrelated settings page was saved.
  test('round-trips the cloud block so an unrelated save cannot reset it', () => {
    const cloud = {
      backend_url: 'https://cloud.staging.example',
      telemetry_enabled: true,
      backups_enabled: false,
      notifications_enabled: false,
      telemetry_outbox_max_bytes: 1073741824,
      telemetry_bulk_anomaly_factor: 2,
      telemetry_bulk_rate_limit_spans_per_sec: 5000,
    }

    const body = buildPlatformSettingsUpdateBody({
      cloud,
      preview_domain: 'apps.example.test',
    } as PlatformSettings)

    expect(body.cloud).toEqual(cloud)
  })

  // Same `#[serde(default)]` trap: `container_logs` carries both the Docker
  // rotation options and the collected-log cache/head budgets (ADR-046), and
  // none of them survived an unrelated save before it was round-tripped.
  // `null` is the explicit "keep this data" choice. Dropping the block would
  // make serde restore the defaults, turning a configured "keep visitors
  // forever" into a 30-day IP cleanup on the next unrelated save.
  test('round-trips analytics retention including the keep (null) windows', () => {
    const analyticsRetention = {
      events_days: 365,
      error_events_days: null,
      visitor_days: 425,
      unreferenced_ip_days: null,
    }

    const body = buildPlatformSettingsUpdateBody({
      analytics_retention: analyticsRetention,
    } as PlatformSettings)

    expect(body.analytics_retention).toEqual(analyticsRetention)
  })

  test('round-trips container log rotation and budgets', () => {
    const containerLogs = {
      max_size: '100m',
      max_file: 5,
      service_max_size: '20m',
      service_max_file: 3,
      cache_mb: 4096,
      head_buffer_mb: 16,
    }

    const body = buildPlatformSettingsUpdateBody({
      container_logs: containerLogs,
      preview_domain: 'apps.example.test',
    } as PlatformSettings)

    expect(body.container_logs).toEqual(containerLogs)
  })

  test('sends the on-demand TLS block the settings page edits', () => {
    const onDemandTls = {
      enabled: true,
      zone: 'apps.example.test',
      max_concurrent: 4,
      hourly_cap: 25,
      deployment_url_mode: 'redirect_to_env',
    }

    const body = buildPlatformSettingsUpdateBody({
      on_demand_tls: onDemandTls,
    } as PlatformSettings)

    expect(body.on_demand_tls).toEqual(onDemandTls)
  })

  test('sends the error spool caps only from the save that edits them', () => {
    const errorIngest = { spool_max_bytes: 512 * 1024 * 1024, max_attempts: 8 }
    const stored = { error_ingest: errorIngest } as PlatformSettings
    expect(
      buildPlatformSettingsUpdateBody(stored, {}).error_ingest
    ).toBeUndefined()
    expect(
      buildPlatformSettingsUpdateBody(stored, { error_ingest: errorIngest })
        .error_ingest
    ).toEqual(errorIngest)
  })

  test('sends the session lifetime from the save that edits it', () => {
    const stored = { session_lifetime_hours: 168 } as PlatformSettings
    expect(
      buildPlatformSettingsUpdateBody(stored, {}).session_lifetime_hours
    ).toBeUndefined()
    expect(
      buildPlatformSettingsUpdateBody(
        { ...stored, session_lifetime_hours: 12 },
        { session_lifetime_hours: 12 }
      ).session_lifetime_hours
    ).toBe(12)
  })

  test('sends the second-factor rules from the save that edits them', () => {
    const stored = {
      require_mfa_for_all_users: false,
      require_mfa_for_admins: true,
    } as PlatformSettings
    const untouched = buildPlatformSettingsUpdateBody(stored, {})
    expect(untouched.require_mfa_for_all_users).toBeUndefined()
    expect(untouched.require_mfa_for_admins).toBeUndefined()
    expect(
      buildPlatformSettingsUpdateBody(
        { ...stored, require_mfa_for_all_users: true },
        { require_mfa_for_all_users: true }
      ).require_mfa_for_all_users
    ).toBe(true)
  })

  test('sends the idle limit and the rule for sensitive actions only from the save that edits them', () => {
    const changes: Partial<PlatformSettings> = {
      require_mfa_for_sensitive_actions: true,
      session_idle_minutes: null,
    }
    const stored = { session_lifetime_hours: 168 } as PlatformSettings
    expect(
      buildPlatformSettingsUpdateBody({ ...stored, ...changes }, changes)
    ).toMatchObject(changes)
    const unrelated = buildPlatformSettingsUpdateBody(
      { ...stored, ...changes },
      {}
    ) as Record<string, unknown>
    for (const name of Object.keys(changes)) {
      expect(unrelated[name]).toBeUndefined()
    }
  })

  test('sends the API access of new projects only from the save that edits it', () => {
    const changes: Partial<PlatformSettings> = {
      default_deployment_api_access: 'none',
    }
    const stored = { session_lifetime_hours: 168 } as PlatformSettings
    expect(
      buildPlatformSettingsUpdateBody({ ...stored, ...changes }, changes)
    ).toMatchObject(changes)
    const unrelated = buildPlatformSettingsUpdateBody(
      { ...stored, ...changes },
      {}
    ) as Record<string, unknown>
    for (const name of Object.keys(changes)) {
      expect(unrelated[name]).toBeUndefined()
    }
  })
})
