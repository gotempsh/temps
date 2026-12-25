// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Command } from 'commander'
import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import * as prompts from '../../ui/prompts.js'
import {
  registerApiKeysCommands,
  allowedFrom,
  computeExpiryIso,
  longestExpiryHint,
  parseAllowedCidrsFlag,
  groupPermissionsByCategory,
  parseApiKeyScope,
  roleTypeForPermissions,
} from './index.js'

describe('computeExpiryIso', () => {
  test('advances by the given number of days from the reference date', () => {
    const from = new Date('2026-01-01T00:00:00.000Z')
    expect(computeExpiryIso('30', from)).toBe('2026-01-31T00:00:00.000Z')
  })

  test('rejects non-numeric input rather than producing an invalid date', () => {
    expect(computeExpiryIso('never')).toBeNull()
  })

  test('rejects zero and negative day counts', () => {
    expect(computeExpiryIso('0')).toBeNull()
    expect(computeExpiryIso('-5')).toBeNull()
  })
})

describe('roleTypeForPermissions', () => {
  test('a chosen permission list makes the key custom', () => {
    expect(roleTypeForPermissions('user', ['projects:read'])).toBe('custom')
  })

  test('no chosen permissions keep the picked role', () => {
    expect(roleTypeForPermissions('user', null)).toBe('user')
    expect(roleTypeForPermissions('reader', [])).toBe('reader')
  })
})

describe('groupPermissionsByCategory', () => {
  test('buckets permissions under their category', () => {
    const permissions = [
      { name: 'a', category: 'Deploy' },
      { name: 'b', category: 'Deploy' },
      { name: 'c', category: 'Monitor' },
    ]
    const grouped = groupPermissionsByCategory(permissions)
    expect([...grouped.keys()]).toEqual(['Deploy', 'Monitor'])
    expect(grouped.get('Deploy')?.map((p) => p.name)).toEqual(['a', 'b'])
    expect(grouped.get('Monitor')?.map((p) => p.name)).toEqual(['c'])
  })

  test('falls back permissions with no category into "Other"', () => {
    // The server may not tag every permission with a category — losing
    // ungrouped permissions from the printed list would hide them entirely.
    const permissions = [{ name: 'legacy', category: null }, { name: 'legacy2' }]
    const grouped = groupPermissionsByCategory(permissions)
    expect(grouped.get('Other')?.map((p) => p.name)).toEqual(['legacy', 'legacy2'])
  })
})


describe('parseApiKeyScope', () => {
  test('keeps optional resource boundaries explicit', () => {
    expect(parseApiKeyScope()).toEqual({project_id:null,environment_id:null})
    expect(parseApiKeyScope('7')).toEqual({project_id:7,environment_id:null})
    expect(parseApiKeyScope('7','9')).toEqual({project_id:7,environment_id:9})
  })
  test('rejects environment without project, invalid and overflowing IDs', () => {
    for (const [project,environment] of [[undefined,'9'],['0',undefined],['7','-1'],['7suffix','9'],['2147483648',undefined]]) {
      expect(parseApiKeyScope(project,environment)).toBeNull()
    }
  })
})

test('invalid resource or owner IDs fail before authentication', async () => {
  const previous = process.exitCode ?? 0
  try {
    for (const flags of [['--environment-id', '9'], ['--owner-user-id', '2147483648']]) {
      const program = new Command()
      registerApiKeysCommands(program)
      process.exitCode = 0
      await program.parseAsync(['apikeys', 'create', ...flags], { from: 'user' })
      expect(process.exitCode).toBe(1)
    }
  } finally { process.exitCode = previous }
})

describe('apikeys create --yes', () => {
  const realFetch = globalThis.fetch
  const savedEnv = { token: process.env.TEMPS_TOKEN, url: process.env.TEMPS_API_URL }
  const spies: { mockRestore: () => void }[] = []
  let bodies: Record<string, unknown>[] = []
  let printed: string[] = []
  // 200 days: longer than the 90 a key gets without an expiry.
  const LOGIN_EXPIRES = new Date(Date.now() + 200 * 24 * 60 * 60 * 1000).toISOString()
  // When set, the server refuses an expiry later than this.
  let loginExpires: string | null = null
  // When set, the server refuses a key that would live longer than this.
  let serverLimitDays: number | null = null
  // When set, the server is from before source networks.
  let ignoresNetworks = false

  beforeEach(() => {
    bodies = []
    ignoresNetworks = false
    printed = []
    loginExpires = null
    serverLimitDays = null
    process.env.TEMPS_TOKEN = 'tk_test'
    process.env.TEMPS_API_URL = 'http://temps.test'
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const request = new Request(input, init)
      if (request.method !== 'POST' || !new URL(request.url).pathname.endsWith('/api-keys')) {
        return new Response('no route', { status: 599 })
      }
      const body = (await request.json()) as Record<string, unknown>
      bodies.push(body)
      if (loginExpires && body.expires_at && new Date(String(body.expires_at)) > new Date(loginExpires)) {
        return new Response(
          JSON.stringify({
            detail: `API key 7 expires at ${loginExpires}`,
            error_code: 'API_KEY_EXCEEDS_CALLER',
            latest_expires_at: loginExpires,
          }),
          { status: 403, headers: { 'Content-Type': 'application/problem+json' } },
        )
      }
      if (serverLimitDays !== null && body.expires_at) {
        const latest = new Date(Date.now() + serverLimitDays * 24 * 60 * 60 * 1000)
        // Like the server, a little past the limit is the client's clock.
        if (new Date(String(body.expires_at)).getTime() > latest.getTime() + 10 * 60 * 1000) {
          return new Response(
            JSON.stringify({
              detail: `API key 'ci' must expire within ${serverLimitDays} days of its creation, the longest this server allows`,
              error_code: 'CREDENTIAL_LIFETIME_TOO_LONG',
              max_lifetime_days: serverLimitDays,
              latest_expires_at: latest.toISOString(),
            }),
            { status: 400, headers: { 'Content-Type': 'application/problem+json' } },
          )
        }
      }
      return new Response(
        JSON.stringify({
          id: 1,
          name: body.name,
          api_key: 'tk_created',
          key_prefix: 'tk_crea',
          role_type: body.role_type,
          permissions: body.permissions,
          ...(ignoresNetworks ? {} : { allowed_cidrs: body.allowed_cidrs }),
          created_at: '2026-01-01T00:00:00Z',
          expires_at: '2027-01-01T00:00:00Z',
        }),
        { status: 201, headers: { 'Content-Type': 'application/json' } },
      )
    }) as typeof fetch
    const capture = (...args: unknown[]) => { printed.push(args.map(String).join(' ')) }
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

  async function create(...argv: string[]) {
    const program = new Command()
    program.exitOverride()
    registerApiKeysCommands(program)
    await program.parseAsync(['apikeys', 'create', '--yes', ...argv], { from: 'user' })
  }

  test('--permissions with a predefined role creates a custom key with exactly those permissions', async () => {
    await create('--name', 'ci', '--role', 'user', '--permissions', 'projects:read, deployments:read')
    expect(bodies).toHaveLength(1)
    expect(bodies[0]!.role_type).toBe('custom')
    expect(bodies[0]!.permissions).toEqual(['projects:read', 'deployments:read'])
    expect(printed.join('\n')).toContain('Using the custom role')
  })

  test('passes the requested owner and exact permissions to the API', async () => {
    await create('--name', 'ci', '--role', 'custom', '--owner-user-id', '42', '--permissions', 'projects:read')
    expect(bodies).toHaveLength(1)
    expect(bodies[0]).toMatchObject({
      owner_user_id: 42,
      role_type: 'custom',
      permissions: ['projects:read'],
    })
  })

  test('a --permissions list with an empty entry creates nothing', async () => {
    const previous = process.exitCode ?? 0
    try {
      await create('--name', 'ci', '--role', 'user', '--permissions', 'projects:read,,')
      expect(bodies).toEqual([])
      expect(process.exitCode).toBe(1)
      expect(printed.join('\n')).toContain('--permissions has an empty entry')
    } finally {
      process.exitCode = previous
    }
  })

  test('--allowed-cidrs sends the networks the key is accepted from', async () => {
    await create('--name', 'ci', '--role', 'reader', '--allowed-cidrs', '203.0.113.0/24, 2001:db8::/32')
    expect(bodies).toHaveLength(1)
    expect(bodies[0]!.allowed_cidrs).toEqual(['203.0.113.0/24', '2001:db8::/32'])
    expect(printed.join('\n')).toContain('203.0.113.0/24')
    expect(printed.join('\n')).not.toContain('did not restrict')
  })

  test('a server that ignores --allowed-cidrs is called out, with how to remove the key', async () => {
    ignoresNetworks = true
    await create('--name', 'ci', '--role', 'reader', '--allowed-cidrs', '203.0.113.0/24')
    const output = printed.join('\n')
    expect(output).toContain('did not restrict this key to --allowed-cidrs: it works from any address')
    expect(output).toContain('temps apikeys remove --id 1')
  })

  test('without --allowed-cidrs or --expires-in neither is sent, so the server defaults apply', async () => {
    await create('--name', 'ci', '--role', 'reader')
    expect(bodies).toHaveLength(1)
    expect(bodies[0]).not.toHaveProperty('allowed_cidrs')
    expect(bodies[0]!.expires_at ?? null).toBeNull()
    expect(printed.join('\n')).toContain('Any address')
  })

  test('an expiry later than the login says how to get the longest one it allows', async () => {
    loginExpires = LOGIN_EXPIRES
    const refused = await create('--name', 'ci', '--role', 'reader', '--expires-in', '365').then(
      () => '',
      (error: Error) => error.message,
    )
    expect(refused).toContain('expires at ' + LOGIN_EXPIRES)
    expect(refused).toContain('The longest --expires-in this login allows is ')
    expect(bodies).toHaveLength(1)
  })

  test('the longest expiry is named in whole days, and left out when less than a day remains', () => {
    const now = new Date('2026-12-22T12:00:00Z')
    expect(longestExpiryHint('2027-10-18T11:00:00Z', now)).toBe('The longest --expires-in this login allows is 299')
    expect(longestExpiryHint('2026-12-23T11:00:00Z', now)).toContain('Leave out --expires-in')
  })

  test('the prompt offers the longest expiry the login allows when the one picked is later', async () => {
    loginExpires = LOGIN_EXPIRES
    const confirm = spyOn(prompts, 'promptConfirm').mockResolvedValue(true)
    spies.push(confirm, spyOn(prompts, 'promptSelect').mockResolvedValue('365'))
    const program = new Command()
    program.exitOverride()
    registerApiKeysCommands(program)
    await program.parseAsync(['apikeys', 'create', '--name', 'ci', '--role', 'reader'], { from: 'user' })
    expect(confirm.mock.calls.at(-1)?.[0].message).toContain('longest life this login allows')
    expect(bodies).toHaveLength(2)
    expect(bodies[0]!.expires_at).toBeString()
    // The date itself: no expiry would mean 90 days, even for a login that
    // lasts longer.
    expect(bodies[1]!.expires_at).toBe(loginExpires)
    expect(printed.join('\n')).toContain('tk_created')
  })

  test('an expiry past the longest lifetime of the server names that limit, not the login', async () => {
    serverLimitDays = 30
    const refused = await create('--name', 'ci', '--role', 'reader', '--expires-in', '365').then(
      () => '',
      (error: Error) => error.message,
    )
    expect(refused).toContain('the longest this server allows')
    expect(refused).toContain('The longest --expires-in this server allows is 30')
    // The console is held to the same limit, and the login is not the reason.
    expect(refused).not.toContain('this login')
    expect(refused).not.toContain('console')
    expect(bodies).toHaveLength(1)
  })

  test('the prompt offers the longest life the server allows when the one picked is past its limit', async () => {
    serverLimitDays = 30
    const confirm = spyOn(prompts, 'promptConfirm').mockResolvedValue(true)
    spies.push(confirm, spyOn(prompts, 'promptSelect').mockResolvedValue('365'))
    const program = new Command()
    program.exitOverride()
    registerApiKeysCommands(program)
    await program.parseAsync(['apikeys', 'create', '--name', 'ci', '--role', 'reader'], { from: 'user' })
    expect(confirm.mock.calls.at(-1)?.[0].message).toBe('Create it with the longest life this server allows instead?')
    expect(bodies).toHaveLength(2)
    // The date the server named, which it accepts.
    const second = new Date(String(bodies[1]!.expires_at)).getTime()
    expect(Math.abs(second - (Date.now() + 30 * 24 * 60 * 60 * 1000))).toBeLessThan(60_000)
    expect(printed.join('\n')).toContain('tk_created')
  })

  test('an --allowed-cidrs list with an empty entry creates nothing', async () => {
    const previous = process.exitCode ?? 0
    try {
      await create('--name', 'ci', '--role', 'reader', '--allowed-cidrs', '203.0.113.0/24,')
      expect(bodies).toEqual([])
      expect(process.exitCode).toBe(1)
      expect(printed.join('\n')).toContain('--allowed-cidrs has an empty entry')
    } finally {
      process.exitCode = previous
    }
  })

  test('a predefined role without --permissions is sent as chosen', async () => {
    await create('--name', 'ci', '--role', 'reader')
    expect(bodies).toHaveLength(1)
    expect(bodies[0]!.role_type).toBe('reader')
    expect(bodies[0]).not.toHaveProperty('owner_user_id')
    expect(bodies[0]!.permissions ?? null).toBeNull()
    expect(printed.join('\n')).not.toContain('Using the custom role')
  })
})

describe('parseAllowedCidrsFlag', () => {
  test('splits on commas, trims and drops repeats', () => {
    expect(parseAllowedCidrsFlag('203.0.113.0/24, 198.51.100.4,203.0.113.0/24')).toEqual({
      ok: true,
      value: ['203.0.113.0/24', '198.51.100.4'],
    })
  })

  test('refuses more networks than a key can list, naming the flag', () => {
    const many = Array.from({ length: 33 }, (_, n) => `10.0.${n}.0/24`).join(',')
    const parsed = parseAllowedCidrsFlag(many, '--set')
    expect(parsed).toEqual({ ok: false, error: '--set lists 33 networks; a key lists at most 32' })
  })

  test('a key without a list prints as usable from any address', () => {
    expect(allowedFrom(null)).toBe('Any address')
    expect(allowedFrom([])).toBe('Any address')
    expect(allowedFrom(['203.0.113.0/24'])).toBe('203.0.113.0/24')
  })
})

describe('apikeys networks', () => {
  const realFetch = globalThis.fetch
  const savedEnv = { token: process.env.TEMPS_TOKEN, url: process.env.TEMPS_API_URL }
  const spies: { mockRestore: () => void }[] = []
  let requests: { method: string, path: string, body: unknown }[] = []
  let printed: string[] = []

  beforeEach(() => {
    requests = []
    printed = []
    process.env.TEMPS_TOKEN = 'tk_test'
    process.env.TEMPS_API_URL = 'http://temps.test'
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const request = new Request(input, init)
      const body = (await request.json()) as { allowed_cidrs?: string[] }
      requests.push({ method: request.method, path: new URL(request.url).pathname, body })
      return new Response(
        JSON.stringify({
          id: 7,
          name: 'ci',
          key_prefix: 'tk_crea',
          role_type: 'reader',
          is_active: true,
          status: 'active',
          created_at: '2026-01-01T00:00:00Z',
          expires_at: '2027-01-01T00:00:00Z',
          allowed_cidrs: body.allowed_cidrs && body.allowed_cidrs.length > 0 ? body.allowed_cidrs : null,
        }),
        { status: 200, headers: { 'Content-Type': 'application/json' } },
      )
    }) as typeof fetch
    const capture = (...args: unknown[]) => { printed.push(args.map(String).join(' ')) }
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

  async function networks(...argv: string[]) {
    const program = new Command()
    program.exitOverride()
    registerApiKeysCommands(program)
    await program.parseAsync(['apikeys', 'networks', ...argv], { from: 'user' })
  }

  test('--set replaces the list with a PATCH of only that field', async () => {
    await networks('--id', '7', '--set', '203.0.113.0/24,2001:db8::/32')
    expect(requests).toHaveLength(1)
    expect(requests[0]!.method).toBe('PATCH')
    expect(requests[0]!.path.endsWith('/api-keys/7')).toBe(true)
    expect(requests[0]!.body).toEqual({ allowed_cidrs: ['203.0.113.0/24', '2001:db8::/32'] })
    expect(printed.join('\n')).toContain('accepted only from 203.0.113.0/24, 2001:db8::/32')
  })

  test('an empty --set is refused here and clears nothing', async () => {
    const previous = process.exitCode ?? 0
    try {
      await networks('--id', '7', '--set', ' , ')
      expect(requests).toEqual([])
      expect(process.exitCode).toBe(1)
    } finally {
      process.exitCode = previous
    }
  })

  test('a server that ignores the list is an error, never a restricted key', async () => {
    globalThis.fetch = (async () => new Response(
      JSON.stringify({ id: 7, name: 'ci', key_prefix: 'tk_crea', role_type: 'reader', is_active: true }),
      { status: 200, headers: { 'Content-Type': 'application/json' } },
    )) as unknown as typeof fetch
    await expect(networks('--id', '7', '--set', '203.0.113.0/24')).rejects.toThrow(
      'did not restrict API key "ci": it still works from any address',
    )
    expect(printed.join('\n')).not.toContain('accepted only from')
  })

  test('a refused widening shows why, with where it can be done', async () => {
    const detail = 'API key 7 cannot be given wider networks by an API key. Sign in to the console to change them.'
    globalThis.fetch = (async () => new Response(
      JSON.stringify({ title: 'Forbidden', status: 403, detail }),
      { status: 403, headers: { 'Content-Type': 'application/problem+json' } },
    )) as unknown as typeof fetch
    await expect(networks('--id', '7', '--set', '0.0.0.0/0')).rejects.toThrow(detail)
  })
})

describe('apikeys list', () => {
  const realFetch = globalThis.fetch
  const savedEnv = { token: process.env.TEMPS_TOKEN, url: process.env.TEMPS_API_URL }
  const spies: { mockRestore: () => void }[] = []
  let printed: string[] = []
  let listBody: Record<string, unknown> = {}

  const key = (id: number, name: string, status: string) => ({
    id,
    name,
    key_prefix: 'tk_example',
    role_type: 'reader',
    permissions: null,
    is_active: true,
    status,
    expiring_soon: false,
    created_at: '2026-01-01T00:00:00Z',
    expires_at: '2026-12-08T00:00:00Z',
    last_used_at: null,
  })

  beforeEach(() => {
    printed = []
    listBody = {
      api_keys: [key(2, 'ci-runner-1', 'expired'), key(1, 'ci-runner-2', 'active')],
      total: 45,
      summary: { active: 30, expired: 10, inactive: 5, expiring_soon: 1, expiring_soon_days: 30 },
    }
    process.env.TEMPS_TOKEN = 'tk_test'
    process.env.TEMPS_API_URL = 'http://temps.test'
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const request = new Request(input, init)
      if (request.method !== 'GET' || !new URL(request.url).pathname.endsWith('/api-keys')) {
        return new Response('no route', { status: 599 })
      }
      return new Response(JSON.stringify(listBody), {
        status: 200,
        headers: { 'Content-Type': 'application/json' },
      })
    }) as typeof fetch
    const capture = (...args: unknown[]) => { printed.push(args.map(String).join(' ')) }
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

  test('an enabled key past its expiry is listed as expired, with the total across pages', async () => {
    const program = new Command()
    program.exitOverride()
    registerApiKeysCommands(program)
    await program.parseAsync(['apikeys', 'list'], { from: 'user' })

    const output = printed.join('\n')
    const expiredRow = output.split('\n').find((line) => line.includes('ci-runner-1')) ?? ''
    expect(expiredRow).toContain('expired')
    expect(expiredRow).not.toContain('active')
    expect(output).toContain('2 of 45')
  })

  test('a page past the last one says so instead of offering to create a key', async () => {
    listBody = { ...listBody, api_keys: [] }
    const program = new Command()
    program.exitOverride()
    registerApiKeysCommands(program)
    await program.parseAsync(['apikeys', 'list', '--page', '4', '--page-size', '20'], { from: 'user' })

    const output = printed.join('\n')
    expect(output).toContain('Page 4 is empty')
    expect(output).toContain('--page 3')
    expect(output).not.toContain('No API keys found')
    expect(output).not.toContain('temps apikeys create')
  })

  for (const [given, applied, lastPage] of [
    ['0', 1, 45],
    ['500', 100, 1],
  ] as const) {
    test(`an empty page suggests a page that exists at the size the server applied (--page-size ${given})`, async () => {
      listBody = { ...listBody, api_keys: [] }
      const program = new Command()
      program.exitOverride()
      registerApiKeysCommands(program)
      await program.parseAsync(['apikeys', 'list', '--page', '46', '--page-size', given], { from: 'user' })

      const output = printed.join('\n')
      expect(output).toContain(`--page ${lastPage} --page-size ${applied}`)
    })
  }

  test('an account with no keys gets the create guidance', async () => {
    listBody = { ...listBody, api_keys: [], total: 0 }
    const program = new Command()
    program.exitOverride()
    registerApiKeysCommands(program)
    await program.parseAsync(['apikeys', 'list'], { from: 'user' })

    const output = printed.join('\n')
    expect(output).toContain('No API keys found')
    expect(output).toContain('temps apikeys create')
  })
})
