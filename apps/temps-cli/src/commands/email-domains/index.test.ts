// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerEmailDomainsCommands } from './index.js'
import { runWithApi } from '../../lib/mock-api.js'

const domain = {
  domain: { id: 31, domain: 'mail.example.com', status: 'pending' },
  dns_records: [],
}

describe('project sender domains', () => {
  test('register sends the domain to the project route', async () => {
    const run = await runWithApi(
      registerEmailDomainsCommands,
      ['email-domains', 'register', '--project-id', '5', '--domain', 'mail.example.com', '--provider-id', '2'],
      { 'POST /projects/5/email-domains': domain },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['POST /projects/5/email-domains'])
    expect(run.bodies[0]?.body).toEqual({ domain: 'mail.example.com', provider_id: 2 })
  })

  test('register leaves the provider to the server when none is given', async () => {
    const run = await runWithApi(
      registerEmailDomainsCommands,
      ['email-domains', 'register', '--project-id', '5', '--domain', 'mail.example.com'],
      { 'POST /projects/5/email-domains': domain },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies[0]?.body).toEqual({ domain: 'mail.example.com' })
  })

  test('register refuses a project id that is not a positive integer before any request', async () => {
    const run = await runWithApi(
      registerEmailDomainsCommands,
      ['email-domains', 'register', '--project-id', 'web', '--domain', 'mail.example.com'],
      {},
    )
    expect(run.requests).toEqual([])
  })

  test('verify with a project uses the project route', async () => {
    const run = await runWithApi(
      registerEmailDomainsCommands,
      ['email-domains', 'verify', '--id', '31', '--project-id', '5'],
      { 'POST /projects/5/email-domains/31/verify': domain },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['POST /projects/5/email-domains/31/verify'])
  })

  test('verify without a project keeps the administrator route', async () => {
    const run = await runWithApi(
      registerEmailDomainsCommands,
      ['email-domains', 'verify', '--id', '31'],
      { 'POST /email-domains/31/verify': domain },
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['POST /email-domains/31/verify'])
  })
})

describe('fallback providers', () => {
  const fallback = {
    domain_id: 31,
    provider_id: 4,
    provider_name: 'Backup SES',
    provider_type: 'ses',
    provider_is_active: true,
    status: 'pending',
    dns_records: [
      {
        record_type: 'TXT',
        name: 'send.example.com',
        value: 'v=spf1 include:two.example ~all',
        combined_value: 'v=spf1 include:one.example include:two.example ~all',
        note: 'A name can have only one SPF record',
        status: 'pending',
      },
      {
        record_type: 'MX',
        name: 'send.example.com',
        value: 'feedback.two.example',
        priority: 0,
        status: 'pending',
      },
    ],
    created_at: '2026-12-03T10:30:00Z',
  }
  const run = (args: string[], routes: Parameters<typeof runWithApi>[2]) =>
    runWithApi(registerEmailDomainsCommands, ['email-domains', ...args], routes)

  test('a provider is added and its records are told', async () => {
    const added = await run(['add-fallback', '--id', '31', '--provider-id', '4'], {
      'POST /email-domains/31/fallback-providers': fallback,
    })
    expect(added.error).toBeUndefined()
    expect(added.bodies[0]?.body).toEqual({ provider_id: 4, existing: false, provider_identity_id: null })
    expect(added.stdout).toContain('v=spf1 include:one.example include:two.example ~all')
    expect(added.stdout).toContain('feedback.two.example (priority 0)')
    expect(added.stdout).not.toContain('~all (priority')
    expect(added.stdout).toContain('verify-fallback --id 31 --provider-id 4')
  })

  test('the order is sent as given', async () => {
    const ordered = await run(['order-fallbacks', '--id', '31', '--provider-ids', '7, 4'], {
      'PUT /email-domains/31/fallback-providers': [fallback],
    })
    expect(ordered.error).toBeUndefined()
    expect(ordered.bodies[0]?.body).toEqual({ provider_ids: [7, 4] })
  })

  test('verifying and removing name the provider', async () => {
    const verified = await run(['verify-fallback', '--id', '31', '--provider-id', '4'], {
      'POST /email-domains/31/fallback-providers/4/verify': { ...fallback, status: 'verified' },
    })
    expect(verified.requests).toEqual(['POST /email-domains/31/fallback-providers/4/verify'])
    expect(verified.stdout).toContain('Backup SES can send')
    const disabled = await run(['verify-fallback', '--id', '31', '--provider-id', '4'], {
      'POST /email-domains/31/fallback-providers/4/verify': {
        ...fallback,
        status: 'verified',
        provider_is_active: false,
      },
    })
    expect(disabled.stdout).not.toContain('can send')
    expect(disabled.stderr).toContain('the provider is disabled')
    const removed = await run(['remove-fallback', '--id', '31', '--provider-id', '4', '--yes'], {
      'DELETE /email-domains/31/fallback-providers/4': {},
    })
    expect(removed.error).toBeUndefined()
    expect(removed.requests).toEqual([
      'DELETE /email-domains/31/fallback-providers/4?delete_from_provider=false',
    ])
  })

  test('ids that are no numbers are refused before any request', async () => {
    for (const args of [
      ['fallbacks', '--id', 'x'],
      ['add-fallback', '--id', '31', '--provider-id', 'x'],
      ['order-fallbacks', '--id', '31', '--provider-ids', '4,x'],
      ['remove-fallback', '--id', '0', '--provider-id', '4', '--yes'],
    ]) {
      expect((await run(args, {})).requests).toEqual([])
    }
  })
})
