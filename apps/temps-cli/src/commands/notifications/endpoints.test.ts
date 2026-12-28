// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { runWithApi } from '../../lib/mock-api.js'
import { registerNotificationsEndpoints } from './endpoints.js'

const setup = (overrides: Record<string, unknown> = {}) => ({
  configured: false,
  email_providers: 2,
  marked_providers: [],
  setup_path: '/settings/notifications',
  ...overrides,
})

const accountEmail = (reply: unknown, ...flags: string[]) =>
  runWithApi(registerNotificationsEndpoints, ['notifications', 'account-email', ...flags], {
    'GET /notification-providers/account-email': reply,
  })

describe('notifications account-email', () => {
  test('reads the setup and says account emails are sent', async () => {
    const run = await accountEmail(
      setup({ configured: true, marked_providers: [{ id: 7, name: 'Account mail', enabled: true }] })
    )
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /notification-providers/account-email'])
    expect(run.stdout).toContain('Account emails are sent')
    expect(run.stdout).toContain('Email providers: 2')
    expect(run.stdout).toContain('Account mail (id 7): enabled')
    expect(run.stdout).not.toContain('Enable it')
  })

  test('a marked but disabled provider is named with the command that enables it', async () => {
    const run = await accountEmail(setup({ marked_providers: [{ id: 7, name: 'Account mail', enabled: false }] }))
    expect(run.error).toBeUndefined()
    expect(run.stderr).toContain('Account emails are not sent')
    expect(run.stdout).toContain('Account mail (id 7): disabled')
    expect(run.stdout).toContain('temps notifications update --id 7 --enabled true')
  })

  test('no marked provider says how to mark one', async () => {
    const run = await accountEmail(setup())
    expect(run.stdout).toContain('Marked for account emails: none')
    expect(run.stdout).toContain('--use-for-account-email')
  })

  test('no email provider says to add one first', async () => {
    const run = await accountEmail(setup({ email_providers: 0 }))
    expect(run.stdout).toContain('Email providers: 0')
    expect(run.stdout).toContain('Add an email provider')
  })

  test('--json prints the reply verbatim', async () => {
    const reply = setup({ marked_providers: [{ id: 7, name: 'Account mail', enabled: false }] })
    const run = await accountEmail(reply, '--json')
    expect(run.error).toBeUndefined()
    expect(JSON.parse(run.stdout)).toEqual(reply)
  })
})

describe('notifications create-email-provider --[no-]use-for-account-email', () => {
  const config = JSON.stringify({
    smtp_host: 'smtp.example.com',
    smtp_port: 587,
    username: 'mailer',
    password: 'not-a-real-password',
    from_address: 'accounts@example.com',
    to_addresses: ['ops@example.com'],
  })
  const created = {
    id: 12,
    name: 'Account mail',
    provider_type: 'email',
    enabled: true,
    config: {},
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
  }
  // An older server creates the provider and drops the field it does not know.
  const oldServer = (_url: URL, body: unknown) => {
    const { use_for_account_email: _ignored, ...rest } = body as Record<string, unknown>
    return { ...created, name: rest.name }
  }
  const currentServer = (_url: URL, body: unknown) => {
    const sent = body as Record<string, unknown>
    return { ...created, name: sent.name, use_for_account_email: sent.use_for_account_email ?? false }
  }
  const create = (server: (url: URL, body: unknown) => unknown, ...flags: string[]) =>
    runWithApi(
      registerNotificationsEndpoints,
      ['notifications', 'create-email-provider', '--name', 'Account mail', '--config', config, ...flags],
      { 'POST /notification-providers/email': server },
    )

  for (const flag of ['--use-for-account-email', '--no-use-for-account-email']) {
    test(`an older server with ${flag} fails and names the provider it created`, async () => {
      const run = await create(oldServer, flag)
      expect(run.requests).toEqual(['POST /notification-providers/email'])
      expect(run.exitCode).not.toBe(0)
      expect(run.stderr).toContain('Email provider "Account mail" (id 12) was created')
      expect(run.stderr).toContain(
        'This server does not support choosing the account email provider; upgrade the server first.'
      )
    })
  }

  test('an older server with --json still fails instead of printing the reply', async () => {
    const run = await create(oldServer, '--use-for-account-email', '--json')
    expect(run.exitCode).not.toBe(0)
    expect(run.stdout).toBe('')
  })

  test('an older server without the flags still creates and succeeds', async () => {
    const run = await create(oldServer)
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.stderr).not.toContain('upgrade the server')
  })

  test('a current server applies the flag and succeeds', async () => {
    for (const flag of ['--use-for-account-email', '--no-use-for-account-email']) {
      const run = await create(currentServer, flag)
      expect(run.error).toBeUndefined()
      expect(run.exitCode).toBe(0)
    }
  })

  test('a reply carrying another value is a failure', async () => {
    const run = await create(
      (url, body) => ({ ...(currentServer(url, body) as object), use_for_account_email: false }),
      '--use-for-account-email',
    )
    expect(run.exitCode).not.toBe(0)
    expect(run.stderr).toContain('(id 12) was created')
    expect(run.stderr).toContain('--use-for-account-email was not applied')
  })
})
