// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { Command } from 'commander'
import { runWithApi } from '../../lib/mock-api.js'
import { registerRevenueConnect, selectProvider, webhookUrl } from './connect.js'
import { registerRevenueEndpoints } from './endpoints.js'

let answer = ''
let asked = 0

const EVENTS = [
  'charge.succeeded',
  'charge.refunded',
  'customer.created',
  'customer.subscription.created',
  'customer.subscription.updated',
  'customer.subscription.deleted',
  'invoice.paid',
]
const stripe = { name: 'stripe', display_name: 'Stripe', recommended_events: EVENTS }
const other = { name: 'other', display_name: 'Other', recommended_events: [] }
const waiting = {
  id: 5,
  project_id: 17,
  provider: 'stripe',
  status: 'awaiting_secret',
  has_secret: false,
  webhook_path: '/webhooks/revenue/stripe/tok',
  webhook_path_token: 'tok',
  last_event_at: null,
  created_at: '2026-01-01T00:00:00Z',
}
const SECRET = 'whsec_cli_test'
const CREATE = 'POST /projects/17/revenue/integrations'
const UPDATE = 'POST /projects/17/revenue/integrations/5/update-secret'
const routes = {
  'GET /revenue/providers': [stripe],
  'GET /settings/public-ingress': {
    effective_url: 'https://temps.example.com/',
    configured: true,
    source: 'external_url',
  },
  [CREATE]: waiting,
  [UPDATE]: { ...waiting, status: 'pending', has_secret: true },
}
const register = (program: Command) => {
  registerRevenueConnect(program.command('revenue'), async () => {
    asked++
    return answer
  })
  registerRevenueEndpoints(program)
}
const run = (argv: string[], overrides: Record<string, unknown> = {}, stdin: string = '') =>
  runWithApi(register, ['revenue', ...argv, '--project', '17'], { ...routes, ...overrides }, { stdin })

describe('temps revenue connect', () => {
  test('gets the public URL and every event without a secret, and says how to finish', async () => {
    const result = await run(['connect'])
    expect(result.error).toBeUndefined()
    expect(result.bodies).toEqual([{ request: CREATE, body: { provider: 'stripe' } }])
    expect(result.stdout).toContain('https://temps.example.com/api/webhooks/revenue/stripe/tok')
    for (const event of EVENTS) expect(result.stdout).toContain(event)
    expect(result.stdout).toContain('Snapshot')
    expect(result.stdout).toContain('temps revenue update-secret 5 --project 17 --signing-secret-stdin')
  })

  test('--json carries the URL and events and never prompts', async () => {
    asked = 0
    const result = await run(['connect', '--json'], {}, 'tty')
    expect(asked).toBe(0)
    expect(JSON.parse(result.stdout)).toMatchObject({
      id: 5,
      status: 'awaiting_secret',
      has_secret: false,
      webhook_url: 'https://temps.example.com/api/webhooks/revenue/stripe/tok',
      recommended_events: EVENTS,
    })
  })

  test('in a terminal the secret is asked for after the URL, trimmed, and never printed', async () => {
    answer = `  ${SECRET}\n`
    const result = await run(['connect'], {}, 'tty')
    expect(result.error).toBeUndefined()
    expect(result.bodies).toEqual([
      { request: CREATE, body: { provider: 'stripe' } },
      { request: UPDATE, body: { signing_secret: SECRET } },
    ])
    expect(result.stdout + result.stderr).not.toContain(SECRET)
  })

  test('an empty answer finishes later instead of sending an empty secret', async () => {
    answer = '   '
    const result = await run(['connect'], {}, 'tty')
    expect(result.bodies).toEqual([{ request: CREATE, body: { provider: 'stripe' } }])
    expect(result.stdout).toContain('temps revenue update-secret 5')
  })

  test('running it again resumes the waiting integration', async () => {
    // The API answers 200 with the same integration.
    const result = await run(['connect'], { [CREATE]: () => Response.json(waiting, { status: 200 }) })
    expect(result.error).toBeUndefined()
    expect(result.stdout).toContain('/webhooks/revenue/stripe/tok')
  })

  test('a URL the provider cannot reach says so, in text and in JSON', async () => {
    const unreachable = {
      effective_url: 'http://localho.st',
      configured: false,
      source: 'external_url_fallback',
      reason: 'third parties cannot reach http://localho.st',
      setup_path: '/settings#public-ingress',
    }
    const text = await run(['connect'], { 'GET /settings/public-ingress': unreachable })
    expect(text.stdout + text.stderr).toContain(unreachable.reason)
    expect(text.stdout).toContain(unreachable.setup_path)
    const json = await run(['connect', '--json'], { 'GET /settings/public-ingress': unreachable })
    expect(JSON.parse(json.stdout).public_url).toEqual({
      configured: false,
      reason: unreachable.reason,
      setup_path: unreachable.setup_path,
    })
    const reachable = await run(['connect'])
    expect(reachable.stdout).not.toContain('Set a public URL')
  })

  test('an already connected provider fails with the API explanation', async () => {
    const result = await run(['connect'], {
      [CREATE]: () =>
        Response.json(
          { title: 'Integration Already Exists', detail: 'Project 17 already has an active integration' },
          { status: 409 },
        ),
    })
    expect(result.error?.message).toContain('already has an active integration')
  })

  test('nothing is created when the public URL cannot be read', async () => {
    const result = await run(['connect'], {
      'GET /settings/public-ingress': () => Response.json({ title: 'Error', detail: 'unavailable' }, { status: 500 }),
    })
    expect(result.error?.message).toContain('public URL')
    expect(result.bodies).toEqual([])
  })
})

describe('the low-level commands', () => {
  test('create-integration without a secret sends none', async () => {
    const result = await run(['create-integration', '--provider', 'stripe', '--json'])
    expect(result.error).toBeUndefined()
    expect(result.bodies).toEqual([{ request: CREATE, body: { provider: 'stripe' } }])
    expect(JSON.parse(result.stdout)).toMatchObject({ status: 'awaiting_secret', has_secret: false })
  })

  test('create-integration with a secret still connects in one shot', async () => {
    const result = await run(['create-integration', '--provider', 'stripe', '--signing-secret-stdin'], {}, `${SECRET}\n`)
    expect(result.error).toBeUndefined()
    expect(result.bodies).toEqual([{ request: CREATE, body: { provider: 'stripe', signing_secret: SECRET } }])
    expect(result.stdout).not.toContain(SECRET)
  })

  test('update-secret finishes the setup', async () => {
    const result = await run(['update-secret', '5', '--signing-secret-stdin'], {}, SECRET)
    expect(result.error).toBeUndefined()
    expect(result.bodies).toEqual([{ request: UPDATE, body: { signing_secret: SECRET } }])
  })

  test('list-integrations shows that one is waiting', async () => {
    const result = await run(['list-integrations'], { 'GET /projects/17/revenue/integrations': [waiting] })
    expect(result.stdout).toContain('status=awaiting_secret')
    expect(result.stdout).toContain('has_secret=false')
  })
})

describe('helpers', () => {
  test('selectProvider takes the named or only provider', () => {
    expect(selectProvider([stripe], undefined)).toBe(stripe)
    expect(selectProvider([stripe, other], 'other')).toBe(other)
    expect(() => selectProvider([stripe, other], undefined)).toThrow(/--provider.*stripe, other/)
    expect(() => selectProvider([stripe], 'nope')).toThrow(/Unknown provider "nope"/)
  })

  test('webhookUrl joins with one slash', () => {
    expect(webhookUrl('https://a.example/', '/webhooks/x')).toBe('https://a.example/api/webhooks/x')
  })
})
