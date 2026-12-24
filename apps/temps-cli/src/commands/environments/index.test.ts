// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe, spyOn } from 'bun:test'
import { Command } from 'commander'
import {
  registerEnvironmentsCommands,
  pickEnvironments,
  resolvePreviewInclusion,
  formatEnvVarValue,
  describeForceHttps,
  formatCpu,
  formatMemory,
  parseResourceUpdate,
  parseReplicaCount,
  generateSecretRequest,
  formatCronRunStatus,
  formatCronRunDuration,
} from './index.js'
import { runWithApi } from '../../lib/mock-api.js'
import { MAX_CPU_MILLICORES } from '../../lib/cpu.js'
import type { EnvironmentVariableResponse } from '../../api/types.gen.js'

/**
 * Run a CLI command the way `temps` does and report how it ended. The API URL
 * points at a closed local port and `process.exit` throws, so if validation
 * ever moved behind `requireAuth` or a request, the test fails here instead of
 * killing the runner or reaching a real server.
 */
async function runCommand(
  register: (program: Command) => void,
  argv: string[]
): Promise<{ exitCode: number | undefined; stderr: string; fetched: boolean }> {
  const saved = { url: process.env.TEMPS_API_URL, token: process.env.TEMPS_TOKEN, exitCode: process.exitCode }
  process.env.TEMPS_API_URL = 'http://127.0.0.1:9'
  process.env.TEMPS_TOKEN = 'test-token-never-sent'
  // Bun ignores undefined; explicitly clear validation failures between runs.
  process.exitCode = 0
  const stderr: string[] = []
  const errSpy = spyOn(console, 'error').mockImplementation((...args: unknown[]) => {
    stderr.push(args.join(' '))
  })
  const logSpy = spyOn(console, 'log').mockImplementation(() => {})
  const exitSpy = spyOn(process, 'exit').mockImplementation(((code?: number) => {
    throw new Error(`process.exit(${code}) called: validation ran after auth`)
  }) as typeof process.exit)
  const fetchSpy = spyOn(globalThis, 'fetch')
  try {
    const program = new Command().exitOverride()
    register(program)
    await program.parseAsync(argv, { from: 'user' })
    return { exitCode: process.exitCode as number | undefined, stderr: stderr.join('\n'), fetched: fetchSpy.mock.calls.length > 0 }
  } finally {
    errSpy.mockRestore()
    logSpy.mockRestore()
    exitSpy.mockRestore()
    fetchSpy.mockRestore()
    process.exitCode = saved.exitCode ?? 0
    if (saved.url === undefined) delete process.env.TEMPS_API_URL
    else process.env.TEMPS_API_URL = saved.url
    if (saved.token === undefined) delete process.env.TEMPS_TOKEN
    else process.env.TEMPS_TOKEN = saved.token
  }
}

function makeVar(overrides: Partial<EnvironmentVariableResponse> = {}): EnvironmentVariableResponse {
  return {
    id: 1,
    key: 'DATABASE_URL',
    value: 'postgres://x',
    is_secret: false,
    include_in_preview: true,
    environments: [],
    ...overrides,
  } as EnvironmentVariableResponse
}

describe('preview variable scope', () => {
  test('the CLI leaves previews excluded until --preview is explicitly supplied', () => {
    for (const [args, expected] of [
      [[], undefined],
      [['--preview'], true],
      [['--no-preview'], false],
    ] as const) {
      const program = new Command()
      registerEnvironmentsCommands(program)
      const set = program.commands.find(command => command.name() === 'environments')!
        .commands.find(command => command.name() === 'vars')!
        .commands.find(command => command.name() === 'set')!
      set.parseOptions([...args])
      expect(set.opts().preview).toBe(expected)
    }
    expect(resolvePreviewInclusion(undefined, false, undefined)).toBe(false)
  })

  test('an update retains the current preview scope unless the operator changes it', () => {
    expect(resolvePreviewInclusion(undefined, true, true)).toBe(true)
    expect(resolvePreviewInclusion(false, true, true)).toBe(false)
    expect(resolvePreviewInclusion(true, true, false)).toBe(true)
  })
})

describe('formatEnvVarValue', () => {
  test('never prints a secret value, even if one somehow arrived on the wire', () => {
    // The API never returns secret plaintext, but the formatter itself must
    // not be the thing that would leak it if that contract ever broke.
    const v = makeVar({ is_secret: true, value: 'super-secret' })
    const out = formatEnvVarValue(v)
    expect(out).not.toContain('super-secret')
    expect(out).toContain('write-only')
  })

  test('shows the plain value for a non-secret variable', () => {
    expect(formatEnvVarValue(makeVar({ value: 'hello' }))).toBe('hello')
  })

  test('renders a missing value as empty rather than "undefined"', () => {
    expect(formatEnvVarValue(makeVar({ value: undefined }))).toBe('')
  })
})

describe('describeForceHttps', () => {
  test('true reads as an explicit always-redirect', () => {
    expect(describeForceHttps(true)).toContain('always redirect')
  })

  test('false reads as an explicit never-redirect', () => {
    expect(describeForceHttps(false)).toContain('never redirect')
  })

  test('null and undefined both read as "inherit", not "disabled"', () => {
    // A missing override must never look the same as an explicit --disable.
    expect(describeForceHttps(null)).toContain('inherit')
    expect(describeForceHttps(undefined)).toContain('inherit')
  })
})

describe('formatCpu', () => {
  test('renders the stored microcores as millicores with the equivalent core count', () => {
    // The API stores CPU in microcores (1_000_000 = one core); the default
    // request of half a core is stored as 500_000.
    expect(formatCpu(500_000)).toBe('500m (0.5 CPU)')
    expect(formatCpu(1_000_000)).toBe('1000m (1 CPU)')
    expect(formatCpu(2_000_000)).toBe('2000m (2 CPU)')
  })

  test('renders an unset limit distinctly from 0', () => {
    expect(formatCpu(null)).toContain('not set')
    expect(formatCpu(undefined)).toContain('not set')
  })
})

describe('formatMemory', () => {
  test('renders sub-GB values in plain MB', () => {
    expect(formatMemory(512)).toBe('512MB')
  })

  test('adds a GB conversion once memory crosses 1024MB', () => {
    expect(formatMemory(2048)).toBe('2048MB (2.0GB)')
  })

  test('renders an unset limit distinctly from 0', () => {
    expect(formatMemory(null)).toContain('not set')
  })
})

describe('parseResourceUpdate', () => {
  test('rejects a non-numeric or non-positive CPU value', () => {
    for (const cpu of ['abc', '0', '-5', '1000abc', '1.5']) {
      const result = parseResourceUpdate({ cpu })
      expect('error' in result && result.error).toContain('CPU must be a positive whole number of millicores')
    }
  })

  test('rejects a CPU limit below Docker minimum of 0.01 cores', () => {
    expect(parseResourceUpdate({ cpu: '9' })).toEqual({
      error: 'CPU must be at least 10 millicores (0.01 cores), got 9',
    })
    expect(parseResourceUpdate({ cpu: '10' })).toEqual({
      body: { cpu_limit: 10_000, cpu_request: 10_000 },
    })
  })

  test('rejects memory with trailing junk or decimals', () => {
    for (const memory of ['512mb', '1.5']) {
      expect(parseResourceUpdate({ memory })).toEqual({ error: 'Memory must be a positive number (MB)' })
    }
  })

  test('rejects a non-numeric or non-positive memory value', () => {
    expect(parseResourceUpdate({ memory: '-5' })).toEqual({
      error: 'Memory must be a positive number (MB)',
    })
  })

  test('converts CPU millicores to the microcores the API stores', () => {
    // 1000 millicores is one core, which the API stores as 1_000_000.
    // Sending the millicore value unconverted would cap the container at
    // 0.001 cores.
    expect(parseResourceUpdate({ cpu: '1000' })).toEqual({
      body: { cpu_limit: 1_000_000, cpu_request: 1_000_000 },
    })
    expect(parseResourceUpdate({ cpu: '500', cpuRequest: '250' })).toEqual({
      body: { cpu_limit: 500_000, cpu_request: 250_000 },
    })
  })

  test('rejects implausibly large CPU values', () => {
    expect(parseResourceUpdate({ cpu: String(MAX_CPU_MILLICORES) })).toEqual({
      body: {
        cpu_limit: MAX_CPU_MILLICORES * 1000,
        cpu_request: MAX_CPU_MILLICORES * 1000,
      },
    })
    const tooBig = parseResourceUpdate({ cpu: String(MAX_CPU_MILLICORES + 1) })
    expect('error' in tooBig && tooBig.error).toContain(`CPU must be at most ${MAX_CPU_MILLICORES} millicores`)
    const requestTooBig = parseResourceUpdate({ cpu: '1000', cpuRequest: String(MAX_CPU_MILLICORES + 1) })
    expect('error' in requestTooBig && requestTooBig.error).toContain(
      `CPU request must be at most ${MAX_CPU_MILLICORES} millicores`
    )
  })

  test('points users of the old microcore workaround at the new unit', () => {
    // CLI 0.1.36 and earlier sent --cpu unconverted, so the docs told users to
    // pass microcores. Those values must not silently become 1000 cores.
    const result = parseResourceUpdate({ cpu: '1000000', cpuRequest: '500000' })
    expect('error' in result && result.error).toContain('divide by 1000')
  })

  test('defaults the request to the limit when no explicit request is given', () => {
    // Otherwise a container gets a limit with no guaranteed minimum, which
    // the scheduler treats as "no request" rather than "same as limit".
    const result = parseResourceUpdate({ cpu: '1000', memory: '512' })
    expect(result).toEqual({
      body: { cpu_limit: 1_000_000, cpu_request: 1_000_000, memory_limit: 512, memory_request: 512 },
    })
  })

  test('an explicit request overrides the limit-derived default', () => {
    const result = parseResourceUpdate({ cpu: '1000', cpuRequest: '250' })
    expect(result).toEqual({ body: { cpu_limit: 1_000_000, cpu_request: 250_000 } })
  })

  test('rejects a non-positive explicit request even when the limit is valid', () => {
    const result = parseResourceUpdate({ cpu: '1000', cpuRequest: '0' })
    expect('error' in result && result.error).toContain('CPU request must be a positive whole number of millicores')
  })

  test('leaves fields untouched when nothing is set', () => {
    expect(parseResourceUpdate({})).toEqual({ body: {} })
  })
})

describe('invalid resource flags', () => {
  // A script using the old `--cpu 1000000` microcore workaround must stop, not
  // print an error and carry on as if the limit had been applied.
  test.each([
    [['--cpu', '1000000', '--cpu-request', '500000'], 'divide by 1000'],
    [['--cpu', '5'], 'at least 10 millicores'],
    [['--cpu', '1000abc'], 'positive whole number of millicores'],
    [['--memory', '512mb'], 'Memory must be a positive number'],
  ])('environments resources %p exits 1 before any request', async (flags, message) => {
    const result = await runCommand(registerEnvironmentsCommands, [
      'environments', 'resources', 'production', '-p', 'my-app', ...flags,
    ])
    expect(result.exitCode).toBe(1)
    expect(result.stderr).toContain(message)
    expect(result.fetched).toBe(false)
  })

  test('environments scale with an invalid replica count exits 1 before any request', async () => {
    const result = await runCommand(registerEnvironmentsCommands, [
      'environments', 'scale', '-p', 'my-app', '--replicas', 'many',
    ])
    expect(result.exitCode).toBe(1)
    expect(result.stderr).toContain('Replicas must be a non-negative number')
    expect(result.fetched).toBe(false)
  })
})

describe('parseReplicaCount', () => {
  test('accepts zero (scale to nothing)', () => {
    expect(parseReplicaCount('0')).toEqual({ replicas: 0 })
  })

  test('rejects a negative count', () => {
    expect(parseReplicaCount('-1')).toEqual({ error: 'Replicas must be a non-negative number' })
  })

  test('rejects non-numeric input', () => {
    expect(parseReplicaCount('many')).toEqual({ error: 'Replicas must be a non-negative number' })
  })

  test('warns, but still succeeds, above 10 replicas', () => {
    const result = parseReplicaCount('25')
    expect(result).toMatchObject({ replicas: 25 })
    expect('warning' in result && result.warning).toContain('25 replicas')
  })

  test('does not warn at or below 10 replicas', () => {
    expect(parseReplicaCount('10')).toEqual({ replicas: 10 })
  })
})

describe('resources placement warnings', () => {
  const environment = {
    id: 7, slug: 'staging', name: 'Staging',
    deployment_config: { memoryLimit: 6144, cpuLimit: 1000000 },
  }
  const routes = {
    'GET /projects/by-slug/app': { id: 4, slug: 'app' },
    'GET /projects/4/environments': [environment],
    'PUT /projects/4/environments/7/settings': environment,
  }

  test('a limit no node can satisfy is warned about after the update', async () => {
    const message = "one replica is configured with 6144 MB of memory (the node has 4096 MB): more than node 'small' (4) has in total, so it can never get that there"
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'resources', 'staging', '-p', 'app', '--memory', '6144', '--cpu', '1000'],
      {
        ...routes,
        'GET /internal/environments/7/placement/explain': {
          environment_id: 7, recommended: [], excluded: [], placement: [4, 4],
          unschedulable: null, unschedulable_reason: null, pinned_by: null,
          warnings: [message],
        },
      })
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.requests).toContain('GET /internal/environments/7/placement/explain')
    expect(`${run.stdout}\n${run.stderr}`).toContain('can never get that there')
  })

  test('an unavailable dry run does not fail the update', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'resources', 'staging', '-p', 'app', '--memory', '6144'],
      {
        ...routes,
        'GET /internal/environments/7/placement/explain': new Response(
          JSON.stringify({ title: 'Forbidden', status: 403 }),
          { status: 403, headers: { 'content-type': 'application/problem+json' } }
        ),
      })
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.stdout).toContain('Resources updated')
  })
})

test('invalid routing JSON fails before authentication or network requests', async () => {
  const result = await runCommand(registerEnvironmentsCommands, ['environments', 'scale', '-p', 'my-app', '--load-balancing', '[3,5]'])
  expect(result.exitCode).toBe(1)
  expect(result.fetched).toBe(false)
  expect(result.stderr).toContain('Invalid --load-balancing JSON')
})


describe('scale routing JSON', () => {
  const policy = { strategy: 'preferred_nodes', preferredNodeIds: [3, 0] }
  const environment = { id: 7, slug: 'production', name: 'Production', deployment_config: { replicas: 2, loadBalancing: policy } }
  const routes = {
    'GET /projects/by-slug/app': { id: 4, slug: 'app' },
    'GET /projects/4/environments': [environment],
  }

  test('reports the policy returned by the settings API', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'scale', '-p', 'app', '--load-balancing', '{"strategy":"preferred_nodes"}', '--json'],
      { ...routes, 'PUT /projects/4/environments/7/settings': environment })
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(JSON.parse(run.stdout)).toEqual({ environment: 'production', replicas: 2, load_balancing: policy })
  })

  test('reports null after clearing the override', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'scale', '-p', 'app', '--load-balancing', 'null', '--json'],
      { ...routes, 'PUT /projects/4/environments/7/settings': { ...environment, deployment_config: { replicas: 2 } } })
    expect(run.error).toBeUndefined()
    expect(JSON.parse(run.stdout).load_balancing).toBeNull()
  })

  test('includes the current policy when inspecting scale', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'scale', '-p', 'app', '--json'], routes)
    expect(run.error).toBeUndefined()
    expect(JSON.parse(run.stdout).load_balancing).toEqual(policy)
  })
})

describe('vars set value sources', () => {
  const SECRET = 's3cr3t-test-value'
  const routes = {
    'GET /projects/by-slug/app': { id: 4, slug: 'app' },
    'GET /projects/4/env-vars': [makeVar({ id: 9, key: 'EXISTING', environments: [{ id: 7, name: 'production' }] as never })],
    'GET /projects/4/environments': [{ id: 7, name: 'production', slug: 'production', is_preview: false }],
    'POST /projects/4/env-vars': (_url: URL, body: unknown) => ({ ...makeVar(), ...(body as object), id: 10, value: '***' }),
    'PUT /projects/4/env-vars/9': (_url: URL, body: unknown) => ({ ...makeVar(), ...(body as object), id: 9, value: '***' }),
  }

  async function fixture(contents: string | Uint8Array): Promise<string> {
    const { mkdtemp, writeFile } = await import('node:fs/promises')
    const { tmpdir } = await import('node:os')
    const { join } = await import('node:path')
    const directory = await mkdtemp(join(tmpdir(), 'temps-vars-set-'))
    const path = join(directory, 'value.txt')
    await writeFile(path, contents, { mode: 0o600 })
    return path
  }

  function sentBody(run: Awaited<ReturnType<typeof runWithApi>>, request: string): Record<string, unknown> {
    const sent = run.bodies.find(b => b.request === request)
    expect(sent).toBeDefined()
    return sent!.body as Record<string, unknown>
  }

  test('--secret --value-file sends the file content exactly, and never prints it', async () => {
    const path = await fixture(`${SECRET}\r\n`)
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'DB_PASSWORD', '--secret', '--value-file', path, '-e', 'production'], routes)
    expect(run.error).toBeUndefined()
    const body = sentBody(run, 'POST /projects/4/env-vars')
    expect(body).toMatchObject({ key: 'DB_PASSWORD', value: `${SECRET}\r\n`, is_secret: true, environment_ids: [7] })
    // The trailing newline is kept, with a hint; the value itself is never echoed.
    expect(run.stderr).toContain('--trim-trailing-newline')
    expect(run.stdout).not.toContain(SECRET)
    expect(run.stderr).not.toContain(SECRET)
  })

  test('--value-stdin sends the piped bytes; --trim-trailing-newline drops one newline', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'DB_PASSWORD', '--secret', '--value-stdin', '--trim-trailing-newline', '-e', 'production'],
      routes, { stdin: `${SECRET}\n` })
    expect(run.error).toBeUndefined()
    expect(sentBody(run, 'POST /projects/4/env-vars').value).toBe(SECRET)
    expect(`${run.stdout}\n${run.stderr}`).not.toContain(SECRET)
  })

  test('--update with --value-file - replaces the value of an existing variable from stdin', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'EXISTING', '--update', '--value-file', '-'],
      routes, { stdin: 'multi\nline\nvalue' })
    expect(run.error).toBeUndefined()
    expect(sentBody(run, 'PUT /projects/4/env-vars/9')).toMatchObject({ key: 'EXISTING', value: 'multi\nline\nvalue', environment_ids: [7] })
  })

  test('the positional value still works, and a leading @ in it stays literal', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'HANDLE', '@team', '-e', 'production'], routes)
    expect(run.error).toBeUndefined()
    expect(sentBody(run, 'POST /projects/4/env-vars').value).toBe('@team')
    expect(run.stderr).not.toContain('deprecated')
  })

  test('--generate-secret has the server make the value: none is sent, typed or printed', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'SESSION_SECRET', '--generate-secret', '48', '-e', 'production'], routes)
    expect(run.error).toBeUndefined()
    expect(sentBody(run, 'POST /projects/4/env-vars')).toMatchObject({
      key: 'SESSION_SECRET',
      value: '',
      is_secret: true,
      generate: { kind: 'secret', bytes: 48 },
      environment_ids: [7],
    })
    expect(run.stdout).toContain('generated secret')
  })

  test('--generate-secret refuses a value beside it, --update and an existing variable', async () => {
    const withValue = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'SESSION_SECRET', 'typed', '--generate-secret', '-e', 'production'], routes)
    expect(withValue.error?.message).toContain('do not also pass one')
    expect(withValue.requests).toEqual([])

    const update = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'EXISTING', '--update', '--generate-secret'], routes)
    expect(update.error?.message).toContain('--generate-secret creates EXISTING')
    expect(update.requests).toEqual([])

    const existing = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'EXISTING', '--generate-secret', '-e', 'production'], routes)
    expect(existing.bodies.some(b => b.request === 'POST /projects/4/env-vars')).toBe(false)
    // A failure, so a script does not go on with the old value.
    expect(existing.error?.message).toContain('EXISTING already exists')
  })

  test('the generated secret request: 32 bytes unless given, 16 to 64', () => {
    expect(generateSecretRequest(undefined)).toBeUndefined()
    expect(generateSecretRequest(true)).toEqual({ kind: 'secret' })
    expect(generateSecretRequest('16')).toEqual({ kind: 'secret', bytes: 16 })
    expect(() => generateSecretRequest('8')).toThrow('from 16 to 64')
    expect(() => generateSecretRequest('65')).toThrow('from 16 to 64')
    expect(() => generateSecretRequest('lots')).toThrow('from 16 to 64')
  })

  test("Laravel's APP_KEY asks for the key its cipher takes, unless bytes are given", () => {
    expect(generateSecretRequest(true, 'APP_KEY')).toEqual({ kind: 'laravel_app_key' })
    expect(generateSecretRequest('laravel', 'ENCRYPTION_KEY')).toEqual({ kind: 'laravel_app_key' })
    // A byte count is a hex secret of that length, whatever the name.
    expect(generateSecretRequest('64', 'APP_KEY')).toEqual({ kind: 'secret', bytes: 64 })
    expect(generateSecretRequest(true, 'SESSION_SECRET')).toEqual({ kind: 'secret' })
  })

  test('two sources fail before any request, naming the flags', async () => {
    const path = await fixture(SECRET)
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'DB_PASSWORD', SECRET, '--value-file', path], routes)
    expect(run.error?.message).toBe('Pass the value for DB_PASSWORD from only one source, got <value> and --value-file')
    expect(run.requests).toEqual([])
  })

  test('--value-stdin on a terminal fails before any request', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'DB_PASSWORD', '--value-stdin'], routes, { stdin: 'tty' })
    expect(run.error?.message).toContain('stdin is a terminal with nothing piped in')
    expect(run.requests).toEqual([])
  })

  test('the environment picker reports a missing terminal with what to pass', async () => {
    const tty = process.stdin.isTTY
    process.stdin.isTTY = false
    try {
      await expect(pickEnvironments([{ name: 'production', value: 7 }], () => { throw new Error('ENXIO') }))
        .rejects.toThrow('pass --environments <names>')
    } finally {
      process.stdin.isTTY = tty
    }
  })

  test('no value and no terminal to prompt on is an error, not a hang', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'set', 'DB_PASSWORD', '--secret'], routes, { stdin: '' })
    expect(run.error?.message).toContain('Missing the value for DB_PASSWORD')
    expect(run.requests).toEqual([])
  })

  test('the help leads with the --secret --value-file and --value-stdin examples', () => {
    const program = new Command()
    registerEnvironmentsCommands(program)
    const set = program.commands.find(c => c.name() === 'environments')!
      .commands.find(c => c.name() === 'vars')!
      .commands.find(c => c.name() === 'set')!
    let help = ''
    set.configureOutput({ writeOut: (text) => { help += text } })
    set.outputHelp()
    expect(help).toContain('temps environments vars set DB_PASSWORD --secret --value-file ./db-password.txt')
    expect(help).toContain('op read op://vault/db/password | temps environments vars set DB_PASSWORD --secret --value-stdin')
    expect(help.indexOf('--value-file ./db-password.txt')).toBeLessThan(help.indexOf('LOG_LEVEL'))
  })
})

describe('vars list --show-values', () => {
  const variable = (id: number, key: string, isSecret = false) => ({
    id,
    key,
    value: isSecret ? null : '***',
    is_secret: isSecret,
    include_in_preview: false,
    created_at: '2026-01-01T00:00:00Z',
    updated_at: '2026-01-01T00:00:00Z',
    environments: [{ id: 7, name: 'Production', slug: 'production' }],
  })
  const revealed = (id: number, key: string, value: string) => ({
    ...variable(id, key),
    value,
  })
  const forbidden = () => new Response(
    JSON.stringify({ title: 'Forbidden', status: 403 }),
    { status: 403, headers: { 'content-type': 'application/problem+json' } }
  )
  const routes = {
    'GET /projects/by-slug/app': { id: 4, slug: 'app' },
    'GET /projects/4/environments': [{ id: 7, name: 'Production', slug: 'production' }],
    'GET /projects/4/env-vars': [
      variable(11, 'LOG_LEVEL'),
      variable(12, 'API_URL'),
      variable(13, 'DB_PASSWORD', true),
    ],
    'GET /projects/4/env-vars/values': {
      variables: [
        revealed(11, 'LOG_LEVEL', 'debug'),
        revealed(12, 'API_URL', 'https://api.example.com'),
      ],
      omitted_secret_keys: ['DB_PASSWORD'],
    },
  }
  const reveals = (requests: string[]) => requests.filter(r => r.includes('/value'))

  test('reveals every value in one request, never the list placeholder', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'list', '--show-values'], routes)
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.stdout).toContain('debug')
    expect(run.stdout).toContain('https://api.example.com')
    expect(run.stdout).not.toContain('***')
    // A write-only secret is labelled and never asked for.
    expect(run.stdout).toContain('(secret)')
    expect(reveals(run.requests)).toEqual(['GET /projects/4/env-vars/values'])
  })

  test('reveals nothing without the flag', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'list'], routes)
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.stdout).not.toContain('debug')
    expect(reveals(run.requests)).toEqual([])
  })

  test('a refused reveal marks every value and fails the command', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'list', '--show-values'],
      { ...routes, 'GET /projects/4/env-vars/values': forbidden() })
    expect(run.exitCode).not.toBe(0)
    expect(run.stdout).toContain('(not readable)')
    expect(run.stdout).not.toContain('***')
    expect(run.stderr).toContain('LOG_LEVEL')
    expect(run.stderr).toContain('API_URL')
    expect(run.stderr).toContain('secrets:read')
  })

  // A server without the route sends `/env-vars/values` to the
  // `/env-vars/{var_id}` handler, which refuses `values` as an ID with a 400;
  // a 404 is handled the same way.
  for (const [status, body] of [
    [400, 'Invalid URL: Cannot parse `values` to a `i32`'],
    [404, JSON.stringify({ title: 'Not Found', status: 404 })],
  ] as const) test(`against a server without the bulk reveal (${status}), each value is revealed by key`, async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'list', '--show-values'],
      {
        ...routes,
        'GET /projects/4/env-vars/values': new Response(body, { status }),
        'GET /projects/4/env-vars/LOG_LEVEL/value': { value: 'debug' },
        'GET /projects/4/env-vars/API_URL/value': forbidden(),
      })
    expect(run.exitCode).not.toBe(0)
    expect(run.stdout).toContain('debug')
    expect(run.stdout).toContain('(not readable)')
    expect(run.stderr).toContain('API_URL')
    expect(reveals(run.requests)).toEqual([
      'GET /projects/4/env-vars/values',
      'GET /projects/4/env-vars/LOG_LEVEL/value?var_id=11',
      'GET /projects/4/env-vars/API_URL/value?var_id=12',
    ])
  })

  test('--json carries revealed values, and null for a secret or a value not returned', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'list', '--show-values', '--json'],
      {
        ...routes,
        'GET /projects/4/env-vars/values': {
          variables: [revealed(11, 'LOG_LEVEL', 'debug')],
          omitted_secret_keys: ['DB_PASSWORD'],
        },
      })
    expect(run.exitCode).not.toBe(0)
    const rows = JSON.parse(run.stdout) as Array<{ key: string; value: string | null }>
    expect(rows.map(r => [r.key, r.value])).toEqual([
      ['LOG_LEVEL', 'debug'],
      ['API_URL', null],
      ['DB_PASSWORD', null],
    ])
  })

  test('a variable renamed between the listing and the reveal is not written under its old name', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'list', '--show-values', '--json'],
      {
        ...routes,
        'GET /projects/4/env-vars/values': {
          variables: [
            revealed(11, 'LOG_LEVEL', 'debug'),
            revealed(12, 'API_BASE_URL', 'https://renamed.example.com'),
          ],
          omitted_secret_keys: ['DB_PASSWORD'],
        },
      })
    expect(run.exitCode).not.toBe(0)
    const rows = JSON.parse(run.stdout) as Array<{ key: string; value: string | null }>
    expect(rows.map(r => [r.key, r.value])).toEqual([
      ['LOG_LEVEL', 'debug'],
      ['API_URL', null],
      ['DB_PASSWORD', null],
    ])
    expect(run.stderr).toContain('API_URL')
  })

  test('vars get reveals only the requested key', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'vars', '-p', 'app', 'get', 'LOG_LEVEL'],
      { ...routes, 'GET /projects/4/env-vars/LOG_LEVEL/value': { value: 'debug' } })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('debug')
    expect(reveals(run.requests)).toEqual([
      'GET /projects/4/env-vars/LOG_LEVEL/value?var_id=11',
    ])
  })
})

// #2463: nothing could turn container exec on, so every exec and terminal
// request was refused. `environments container-exec` reads and writes the
// environment's `container_exec_enabled` setting.
describe('environments container-exec', () => {
  const environment = (enabled: boolean) => ({
    id: 7, slug: 'production', name: 'Production',
    deployment_config: { containerExecEnabled: enabled },
  })

  test('--enable sends container_exec_enabled: true to the settings endpoint', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'container-exec', 'production', '-p', 'app', '--enable', '--json'],
      {
        'GET /projects/by-slug/app': { id: 4, slug: 'app' },
        'GET /projects/4/environments': [environment(false)],
        'PUT /projects/4/environments/7/settings': environment(true),
      })
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    const sent = run.bodies.find(b => b.request === 'PUT /projects/4/environments/7/settings')
    expect(sent?.body).toEqual({ container_exec_enabled: true })
    // A server that does not answer the host policy read: unknown, not "no".
    expect(JSON.parse(run.stdout)).toEqual({
      environment: 'production', container_exec_enabled: true,
      denied_by_host_policy: null, host_policy_reason: null,
    })
  })

  test('--disable sends container_exec_enabled: false', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'container-exec', 'production', '-p', 'app', '--disable', '--json'],
      {
        'GET /projects/by-slug/app': { id: 4, slug: 'app' },
        'GET /projects/4/environments': [environment(true)],
        'PUT /projects/4/environments/7/settings': environment(false),
      })
    expect(run.exitCode).toBe(0)
    const sent = run.bodies.find(b => b.request === 'PUT /projects/4/environments/7/settings')
    expect(sent?.body).toEqual({ container_exec_enabled: false })
  })

  // The server takes both permissions whenever the field is sent, turning it
  // off included, so --disable documents them as --enable does.
  test('--enable and --disable both name the permissions they need', () => {
    const program = new Command()
    registerEnvironmentsCommands(program)
    const command = program.commands
      .find(c => c.name() === 'environments')
      ?.commands.find(c => c.name() === 'container-exec')
    for (const flag of ['--enable', '--disable']) {
      const description = command?.options.find(o => o.long === flag)?.description ?? ''
      expect(description).toContain('environments:write')
      expect(description).toContain('containers:exec')
    }
  })

  test('a numeric --project is the project ID, not a slug to look up', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'container-exec', 'production', '--project', '4', '--enable', '--json'],
      {
        'GET /projects/4/environments': [environment(false)],
        'PUT /projects/4/environments/7/settings': environment(true),
      })
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
    expect(run.requests.some(r => r.startsWith('GET /projects/by-slug/'))).toBe(false)
    const sent = run.bodies.find(b => b.request === 'PUT /projects/4/environments/7/settings')
    expect(sent?.body).toEqual({ container_exec_enabled: true })
  })

  test('without a flag it only reads the setting', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'container-exec', 'production', '-p', 'app', '--json'],
      {
        'GET /projects/by-slug/app': { id: 4, slug: 'app' },
        'GET /projects/4/environments': [environment(false)],
      })
    expect(run.exitCode).toBe(0)
    expect(run.requests.some(r => r.startsWith('PUT '))).toBe(false)
    expect(JSON.parse(run.stdout)).toEqual({
      environment: 'production', container_exec_enabled: false,
      denied_by_host_policy: null, host_policy_reason: null,
    })
  })

  test('a refusal from the server fails the command with its reason', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'container-exec', 'production', '-p', 'app', '--enable'],
      {
        'GET /projects/by-slug/app': { id: 4, slug: 'app' },
        'GET /projects/4/environments': [environment(false)],
        'PUT /projects/4/environments/7/settings': new Response(
          JSON.stringify({ title: 'Insufficient Permissions', detail: 'containers:exec is required', status: 403 }),
          { status: 403, headers: { 'content-type': 'application/problem+json' } }
        ),
      })
    expect(run.error?.message).toContain('containers:exec')
  })

  test('--enable and --disable together are refused before any request', async () => {
    const run = await runWithApi(registerEnvironmentsCommands,
      ['environments', 'container-exec', 'production', '-p', 'app', '--enable', '--disable'],
      {})
    expect(run.requests).toEqual([])
    expect(`${run.stdout}\n${run.stderr}`).toContain('Pass only one of --enable or --disable')
  })

  // Regression: on a server whose host policy denies `container_exec`, the
  // command said "Container exec allowed" and that the containers accept
  // exec, while every session was refused.
  describe('on a server whose host policy refuses container exec', () => {
    const AVAILABILITY = 'GET /projects/4/environments/7/container-exec'
    const reason = 'Host policy on control-plane denies `container_exec` (opening an exec session or terminal in a workload). Edit the host policy file on that machine and restart Temps there.'
    const refusedHere = { denied_by_host_policy: true, reason }
    const allowedHere = { denied_by_host_policy: false, reason: null }
    const output = (run: { stdout: string; stderr: string }) => `${run.stdout}\n${run.stderr}`

    test('the status says the setting has no effect, and why', async () => {
      const run = await runWithApi(registerEnvironmentsCommands,
        ['environments', 'container-exec', 'production', '-p', 'app'],
        {
          'GET /projects/by-slug/app': { id: 4, slug: 'app' },
          'GET /projects/4/environments': [environment(true)],
          [AVAILABILITY]: refusedHere,
        })
      expect(run.exitCode).toBe(0)
      expect(output(run)).toContain('allowed here, but refused by this server\'s host policy')
      expect(output(run)).toContain('This server\'s host policy refuses container exec')
      expect(output(run)).toContain(reason)
      expect(output(run)).not.toContain('open a shell in the containers')
    })

    test('--json carries the denial and the reason next to the saved setting', async () => {
      const run = await runWithApi(registerEnvironmentsCommands,
        ['environments', 'container-exec', 'production', '-p', 'app', '--json'],
        {
          'GET /projects/by-slug/app': { id: 4, slug: 'app' },
          'GET /projects/4/environments': [environment(true)],
          [AVAILABILITY]: refusedHere,
        })
      expect(JSON.parse(run.stdout)).toEqual({
        environment: 'production', container_exec_enabled: true,
        denied_by_host_policy: true, host_policy_reason: reason,
      })
    })

    test('--enable saves the setting and says this server refuses it', async () => {
      const run = await runWithApi(registerEnvironmentsCommands,
        ['environments', 'container-exec', 'production', '-p', 'app', '--enable'],
        {
          'GET /projects/by-slug/app': { id: 4, slug: 'app' },
          'GET /projects/4/environments': [environment(false)],
          'PUT /projects/4/environments/7/settings': environment(true),
          [AVAILABILITY]: refusedHere,
        })
      expect(run.error).toBeUndefined()
      expect(run.exitCode).toBe(0)
      const sent = run.bodies.find(b => b.request === 'PUT /projects/4/environments/7/settings')
      expect(sent?.body).toEqual({ container_exec_enabled: true })
      expect(output(run)).toContain('saved as allowed for app/production, but this server refuses it')
      expect(output(run)).toContain(reason)
      expect(output(run)).not.toContain('Container exec allowed for')
      expect(output(run)).not.toContain('This allows')
    })

    test('--enable --json carries the denial too', async () => {
      const run = await runWithApi(registerEnvironmentsCommands,
        ['environments', 'container-exec', 'production', '-p', 'app', '--enable', '--json'],
        {
          'GET /projects/by-slug/app': { id: 4, slug: 'app' },
          'GET /projects/4/environments': [environment(false)],
          'PUT /projects/4/environments/7/settings': environment(true),
          [AVAILABILITY]: refusedHere,
        })
      expect(JSON.parse(run.stdout)).toEqual({
        environment: 'production', container_exec_enabled: true,
        denied_by_host_policy: true, host_policy_reason: reason,
      })
    })

    test('--disable is never blocked, and is sent before the server is asked', async () => {
      const run = await runWithApi(registerEnvironmentsCommands,
        ['environments', 'container-exec', 'production', '-p', 'app', '--disable'],
        {
          'GET /projects/by-slug/app': { id: 4, slug: 'app' },
          'GET /projects/4/environments': [environment(true)],
          'PUT /projects/4/environments/7/settings': environment(false),
          [AVAILABILITY]: refusedHere,
        })
      expect(run.error).toBeUndefined()
      expect(run.exitCode).toBe(0)
      const sent = run.bodies.find(b => b.request === 'PUT /projects/4/environments/7/settings')
      expect(sent?.body).toEqual({ container_exec_enabled: false })
      expect(run.requests.indexOf('PUT /projects/4/environments/7/settings'))
        .toBeLessThan(run.requests.indexOf(AVAILABILITY))
      expect(output(run)).toContain('Container exec refused for app/production')
    })

    test('--enable says so when the host policy could not be read', async () => {
      const run = await runWithApi(registerEnvironmentsCommands,
        ['environments', 'container-exec', 'production', '-p', 'app', '--enable'],
        {
          'GET /projects/by-slug/app': { id: 4, slug: 'app' },
          'GET /projects/4/environments': [environment(false)],
          'PUT /projects/4/environments/7/settings': environment(true),
          [AVAILABILITY]: new Response('{}', { status: 500 }),
        })
      expect(run.error).toBeUndefined()
      expect(run.exitCode).toBe(0)
      expect(output(run)).toContain('Container exec allowed for app/production')
      expect(output(run)).toContain('unless the host policy of the machine a container runs on refuses them')
      expect(output(run)).toContain('Could not check this server\'s own host policy')
    })

    test('a server that does not refuse it reports the setting, not that containers accept exec', async () => {
      const run = await runWithApi(registerEnvironmentsCommands,
        ['environments', 'container-exec', 'production', '-p', 'app', '--enable'],
        {
          'GET /projects/by-slug/app': { id: 4, slug: 'app' },
          'GET /projects/4/environments': [environment(false)],
          'PUT /projects/4/environments/7/settings': environment(true),
          [AVAILABILITY]: allowedHere,
        })
      expect(output(run)).toContain('Container exec allowed for app/production')
      expect(output(run)).toContain('unless the host policy of the machine a container runs on refuses them')
      expect(output(run)).not.toContain('refused by')
      expect(output(run)).not.toContain('Could not check')

      const status = await runWithApi(registerEnvironmentsCommands,
        ['environments', 'container-exec', 'production', '-p', 'app', '--json'],
        {
          'GET /projects/by-slug/app': { id: 4, slug: 'app' },
          'GET /projects/4/environments': [environment(true)],
          [AVAILABILITY]: allowedHere,
        })
      expect(JSON.parse(status.stdout)).toEqual({
        environment: 'production', container_exec_enabled: true,
        denied_by_host_policy: false, host_policy_reason: null,
      })
    })
  })
})

describe('cron execution history', () => {
  test('a call still waiting for its answer shows running, not status 0 and 0ms', () => {
    const running = { state: 'running', status_code: 0, response_time_ms: 0 } as const
    expect(formatCronRunStatus(running)).toBe('running')
    expect(formatCronRunDuration(running)).toBe('-')
  })

  test('an answered call shows its status code and duration', () => {
    const answered = { state: 'failed', status_code: 503, response_time_ms: 42 } as const
    expect(formatCronRunStatus(answered)).toBe('503')
    expect(formatCronRunDuration(answered)).toBe('42ms')
    expect(formatCronRunStatus({ state: 'succeeded', status_code: 204, response_time_ms: 7 })).toBe('204')
  })

  test('a skipped occurrence and a call that never got an answer show their state', () => {
    const skipped = { state: 'skipped', status_code: 0, response_time_ms: 0 } as const
    expect(formatCronRunStatus(skipped)).toBe('skipped')
    expect(formatCronRunDuration(skipped)).toBe('-')
    expect(formatCronRunStatus({ state: 'failed', status_code: 0, response_time_ms: 0 })).toBe('failed')
  })
})

// #2538: a numeric --project is the project ID for every environments
// subcommand, as the help text says, not a slug lookup for "4".
describe('numeric --project on environments subcommands', () => {
  const environment = { id: 7, slug: 'production', name: 'Production', deployment_config: {} }
  const routes = {
    'GET /projects/4/environments': [environment],
    'GET /projects/4/env-vars': [],
    'POST /projects/4/environments': environment,
    'DELETE /projects/4/environments/7': {},
    'GET /projects/4/environments/7/crons': [],
  }

  test.each([
    ['list', ['environments', 'list', '--project', '4', '--json']],
    ['create', ['environments', 'create', '--project', '4', '--name', 'staging', '--branch', 'staging']],
    ['vars list', ['environments', 'vars', '--project', '4', 'list', '--json']],
    ['vars export', ['environments', 'vars', '--project', '4', 'export']],
    ['resources', ['environments', 'resources', 'production', '--project', '4']],
    ['timeouts', ['environments', 'timeouts', 'production', '--project', '4']],
    ['force-https', ['environments', 'force-https', 'production', '--project', '4']],
    ['scale', ['environments', 'scale', '--project', '4', '--json']],
    ['crons list', ['environments', 'crons', '--project', '4', '-e', 'production', 'list', '--json']],
  ])('%s resolves --project 4 without a slug lookup', async (_name, argv) => {
    const run = await runWithApi(registerEnvironmentsCommands, argv, routes)
    expect(run.requests.some(r => r.startsWith('GET /projects/by-slug/'))).toBe(false)
    expect(run.requests.some(r => r.startsWith('GET /projects/4/') || r.startsWith('POST /projects/4/'))).toBe(true)
  })
})
