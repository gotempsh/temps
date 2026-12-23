// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerDnsProvidersCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

describe('dns-provider domains add', () => {
  test('sends the generated-hostname settings', async () => {
    const run = await runWithApi(
      registerDnsProvidersCommands,
      ['dns-provider', 'domains', 'add', '--id', '2', '-d', 'example.com', '--generated-hostname-mode', 'flat', '--sync-generated-records', '--no-proxied-by-default'],
      { 'POST /dns-providers/2/domains': { id: 1, domain: 'example.com' } },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({
      domain: 'example.com',
      generated_hostname_mode: 'flat',
      sync_generated_records: true,
      proxied_by_default: false,
    })
    const bad = await runWithApi(registerDnsProvidersCommands, ['dns-provider', 'domains', 'add', '--id', '2', '-d', 'example.com', '--generated-hostname-mode', 'deep'], {})
    expect(bad.error?.message).toMatch(/--generated-hostname-mode must be one of standard, flat/)
    expect(bad.requests).toEqual([])
  })
})

describe('dns-provider domains verify', () => {
  const verify = (zone: Record<string, unknown>) =>
    runWithApi(
      registerDnsProvidersCommands,
      ['dns-provider', 'domains', 'verify', '--provider-id', '2', '-d', 'example.com'],
      { 'POST /dns-providers/2/domains/example.com/verify': { id: 1, domain: 'example.com', ...zone } },
    )

  test('says that write access is unconfirmed when the provider only showed the zone exists', async () => {
    const run = await verify({ verified: true, zone_access_ok: null })
    expect(run.error).toBeUndefined()
    const output = run.stdout.concat(run.stderr)
    expect(output).toMatch(/verified successfully/)
    expect(output).toMatch(/Write access is not confirmed until the first DNS change/)
  })

  test('says nothing about write access once the provider confirmed it, or when the zone is not verified', async () => {
    const confirmed = await verify({ verified: true, zone_access_ok: true })
    expect(confirmed.stdout.concat(confirmed.stderr)).not.toMatch(/Write access is not confirmed/)
    const failed = await verify({ verified: false, zone_access_ok: null, verification_error: 'zone not found' })
    const output = failed.stdout.concat(failed.stderr)
    expect(output).toMatch(/could not be verified/)
    expect(output).not.toMatch(/Write access is not confirmed/)
  })
})
