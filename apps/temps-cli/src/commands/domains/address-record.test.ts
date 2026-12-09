// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Drives `domains address-record` against a stubbed `fetch`: the domain is
 * found by its exact name on the server, never by scanning one page of
 * `domains list`, and a failed lookup is reported as itself, not as
 * "not found".
 */

import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import { Command } from 'commander'
import { registerDomainsCommands } from './index.js'

const DOMAIN = { id: 77, domain: 'myapp.apps.example.com', status: 'pending', is_wildcard: false }
const PLAN = {
  availability: 'ready',
  domain: DOMAIN.domain,
  name: 'myapp.apps',
  record_type: 'A',
  value: '203.0.113.10',
  zone: 'example.com',
  provider: { id: 3, name: 'Cloudflare (example)', provider_type: 'cloudflare' },
  record_scope: ['apps.example.com'],
  proxy: { supported: true, default_proxied: false, note: null },
  reason: null,
  setup_path: null,
}

const realFetch = globalThis.fetch
const savedEnv = { token: process.env.TEMPS_TOKEN, url: process.env.TEMPS_API_URL }
const spies: { mockRestore: () => void }[] = []
let paths: string[] = []
let printed: string[] = []
/** What the by-host lookup answers. */
let lookup: () => Response

beforeEach(() => {
  paths = []
  printed = []
  lookup = () => Response.json(DOMAIN)
  process.env.TEMPS_TOKEN = 'tk_test'
  process.env.TEMPS_API_URL = 'http://temps.test'
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = new URL(new Request(input, init).url)
    const path = decodeURIComponent(url.pathname)
    paths.push(path)
    if (path.endsWith(`/domains/by-host/${DOMAIN.domain}`)) return lookup()
    if (path.includes('/domains/by-host/')) {
      return Response.json({ title: 'Domain not found', status: 404, detail: 'no such domain' }, { status: 404 })
    }
    if (path.endsWith(`/domains/${DOMAIN.id}/address-record`)) return Response.json(PLAN)
    return new Response('no route', { status: 599 })
  }) as typeof fetch
  const capture = (...args: unknown[]) => {
    printed.push(args.map(String).join(' '))
  }
  spies.push(spyOn(console, 'log').mockImplementation(capture))
  spies.push(spyOn(console, 'warn').mockImplementation(capture))
  spies.push(spyOn(console, 'error').mockImplementation(capture))
})

afterEach(() => {
  globalThis.fetch = realFetch
  for (const s of spies.splice(0)) s.mockRestore()
  if (savedEnv.token === undefined) delete process.env.TEMPS_TOKEN
  else process.env.TEMPS_TOKEN = savedEnv.token
  if (savedEnv.url === undefined) delete process.env.TEMPS_API_URL
  else process.env.TEMPS_API_URL = savedEnv.url
})

async function run(...argv: string[]) {
  const program = new Command()
  program.exitOverride()
  registerDomainsCommands(program)
  await program.parseAsync(['domains', ...argv], { from: 'user' })
}

describe('domains address-record', () => {
  test('finds the domain by its exact name and shows its plan', async () => {
    await run('address-record', '--domain', DOMAIN.domain, '--json')

    expect(paths.some((p) => p.endsWith(`/domains/by-host/${DOMAIN.domain}`))).toBe(true)
    expect(paths.some((p) => /\/domains\/?$/.test(p))).toBe(false)
    expect(paths.some((p) => p.endsWith(`/domains/${DOMAIN.id}/address-record`))).toBe(true)
    expect(printed.join('\n')).toContain('203.0.113.10')
  })

  test('a domain the server does not know is reported as not found', async () => {
    await expect(run('address-record', '--domain', 'other.example.com', '--json')).rejects.toThrow(
      'Domain other.example.com not found',
    )
    expect(paths.some((p) => p.includes('/address-record'))).toBe(false)
  })

  test('a failed lookup is reported as the failure, not as not found', async () => {
    lookup = () =>
      Response.json(
        { title: 'Internal Server Error', status: 500, detail: 'database unavailable' },
        { status: 500 },
      )

    const outcome = run('address-record', '--domain', DOMAIN.domain, '--json')
    await expect(outcome).rejects.toThrow('database unavailable')
    await expect(outcome).rejects.not.toThrow('not found')
  })
})
