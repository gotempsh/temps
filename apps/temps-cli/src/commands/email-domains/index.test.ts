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
