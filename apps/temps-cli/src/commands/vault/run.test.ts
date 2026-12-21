// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, describe, expect, test } from 'bun:test'
import { spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import tls from 'node:tls'
import {
  END_CONCURRENCY,
  endSessions,
  AgentApiError,
  AgentSessionApi,
  DUPLICATE_SIGNAL_MS,
  FORCE_WINDOW_MS,
  childEnvironment,
  interruptAction,
  normalizeBaseUrl,
  renewalRefused,
  runUnderVault,
} from './run'

const KEY = 'tkv_agent-key-for-tests'
const SERVER_NAME = 'vault-agent-proxy.temps.invalid'
const PLACEHOLDER = 'temps-vault-placeholder'

/** A self-signed listener certificate, made per run: nothing is committed. */
function makeCertificate(directory: string): { cert: string; key: string } | undefined {
  const certPath = join(directory, 'listener.pem')
  const keyPath = join(directory, 'listener.key')
  const result = spawnSync('openssl', [
    'req', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:prime256v1', '-nodes',
    '-keyout', keyPath, '-out', certPath, '-days', '1', '-subj', '/CN=Temps vault agent proxy',
    '-addext', `subjectAltName=DNS:${SERVER_NAME}`,
  ])
  if (result.status !== 0) return undefined
  return { cert: readFileSync(certPath, 'utf8'), key: readFileSync(keyPath, 'utf8') }
}

interface FakeTemps {
  url: string
  calls: string[]
  heads: string[]
  /** Lifetime of each session it starts, in milliseconds. */
  lifetimeMs: number
  renewStatus: number
  /** Answers given to the next renewals, before `renewStatus` applies. */
  renewQueue: Array<{ status: number; title: string }>
  /** The CA a renewal returns, as after a Temps restart; the listener's by default. */
  renewCa?: string
  /** How many session ends to answer with a 500 before succeeding. */
  endFailures: number
  close(): void
}

// Made at load, so `skipIf` below sees whether openssl could make it.
const scratch = mkdtempSync(join(tmpdir(), 'vault-run-test-'))
const certificate = makeCertificate(scratch)
afterAll(() => rmSync(scratch, { recursive: true, force: true }))

/**
 * The session API and the TLS listener of a Temps server. The listener
 * records each tunnel's head, answers 200 and echoes what follows.
 */
async function fakeTemps(): Promise<FakeTemps> {
  const { cert, key } = certificate!
  const heads: string[] = []
  const listener = tls.createServer({ cert, key, minVersion: 'TLSv1.3' }, (socket) => {
    let buffered = ''
    const onData = (chunk: Buffer) => {
      buffered += chunk.toString('latin1')
      const end = buffered.indexOf('\r\n\r\n')
      if (end === -1) return
      socket.off('data', onData)
      heads.push(buffered.slice(0, end + 4))
      socket.write('HTTP/1.1 200 OK\r\n\r\n')
      const rest = buffered.slice(end + 4)
      if (rest) socket.write(rest)
      socket.on('data', (more) => socket.write(more))
    }
    socket.on('data', onData)
    socket.on('error', () => socket.destroy())
  })
  await new Promise<void>((resolve) => listener.listen(0, '127.0.0.1', resolve))
  const listenerPort = (listener.address() as { port: number }).port
  let counter = 0
  const state: FakeTemps = {
    url: '',
    calls: [],
    heads,
    lifetimeMs: 600_000,
    renewStatus: 201,
    renewQueue: [],
    endFailures: 0,
    close: () => {
      api.stop(true)
      listener.close()
    },
  }
  const session = (body: { env?: string[] }, renewal = false) => {
    counter += 1
    return {
      session_id: `session_${counter}`,
      token: `tvs_token_${counter}`,
      expires_at: new Date(Date.now() + state.lifetimeMs).toISOString(),
      vault_id: 'vault_test',
      bundle_id: 'bundle_test',
      bundle_version: 1,
      proxy: { host: '127.0.0.1', port: listenerPort, server_name: SERVER_NAME, certificate_pem: cert },
      ca_certificate_pem: renewal && state.renewCa ? state.renewCa : cert,
      placeholders: [
        { name: 'ANTHROPIC_API_KEY', value: PLACEHOLDER },
        ...(body.env ?? []).map((name) => ({ name, value: PLACEHOLDER })),
      ],
      services: [{ id: 'svc_test', name: 'Model API', origin: 'https://api.example.com', provider: 'anthropic' }],
    }
  }
  const api = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    async fetch(request) {
      const path = new URL(request.url).pathname
      state.calls.push(`${request.method} ${path} ${request.headers.get('authorization')}`)
      if (request.headers.get('authorization') !== `Bearer ${KEY}`) {
        return new Response('{"detail":"no"}', { status: 401 })
      }
      if (request.method === 'POST' && path === '/api/vault-agent/sessions') {
        return Response.json(session(await request.json()), { status: 201 })
      }
      if (request.method === 'POST' && path.endsWith('/renew')) {
        const queued = state.renewQueue.shift()
        if (queued) {
          return Response.json({ title: queued.title, detail: queued.title }, { status: queued.status })
        }
        if (state.renewStatus !== 201) {
          return Response.json({ detail: 'Agent key 5 is revoked or expired' }, { status: state.renewStatus })
        }
        return Response.json(session(await request.json(), true), { status: 201 })
      }
      if (request.method === 'DELETE') {
        if (state.endFailures > 0) {
          state.endFailures -= 1
          return Response.json({ detail: 'unavailable' }, { status: 500 })
        }
        return new Response(null, { status: state.renewStatus === 403 ? 401 : 204 })
      }
      return new Response('not found', { status: 404 })
    },
  })
  state.url = `http://127.0.0.1:${api.port}`
  return state
}

/**
 * The command under test: records its environment, sends one tunnel through
 * the lowercase https_proxy (the spelling curl and many tools prefer) and
 * checks the echo, then sleeps and exits with code 7.
 */
function agentScript(directory: string, sleepMs: number): string {
  const path = join(directory, `agent-${Math.random().toString(36).slice(2)}.ts`)
  writeFileSync(
    path,
    `
import net from 'node:net'
import { writeFileSync, readFileSync } from 'node:fs'
const out = process.argv[2]
const proxy = new URL(process.env.https_proxy)
const auth = Buffer.from(decodeURIComponent(proxy.username) + ':' + decodeURIComponent(proxy.password)).toString('base64')
const echoed = await new Promise((resolve) => {
  const socket = net.connect(Number(proxy.port), proxy.hostname, () => {
    socket.write('CONNECT api.example.com:443 HTTP/1.1\\r\\nHost: api.example.com:443\\r\\nProxy-Authorization: Basic ' + auth + '\\r\\n\\r\\n')
  })
  let reply = ''
  socket.on('data', (chunk) => {
    reply += chunk.toString()
    if (reply.includes('\\r\\n\\r\\n') && !reply.includes('ping')) socket.write('ping')
    if (reply.endsWith('ping')) { socket.end(); resolve(reply) }
  })
  socket.on('error', (error) => resolve('error: ' + error.message))
})
writeFileSync(out, JSON.stringify({ env: process.env, echoed, ca: readFileSync(process.env.SSL_CERT_FILE, 'utf8') }))
await Bun.sleep(${sleepMs})
process.exit(7)
`,
  )
  return path
}

const withOpenssl = () => certificate !== undefined

/** Whether `path` is a directory. */
function readdirSafe(path: string): boolean {
  try {
    readdirSync(path)
    return true
  } catch {
    return false
  }
}

describe('temps vault run', () => {
  test('refuses a key that is not an agent key before calling Temps', async () => {
    let called = false
    await expect(
      runUnderVault({
        baseUrl: 'http://127.0.0.1:9',
        apiKey: 'tk_regular',
        command: ['true'],
        fetchImpl: (async () => {
          called = true
          return new Response()
        }) as unknown as typeof fetch,
      }),
    ).rejects.toThrow('agent key (tkv_')
    expect(called).toBe(false)
  })

  test('the command never sees the key or the session token', () => {
    const env = childEnvironment(
      {
        PATH: '/bin',
        TEMPS_API_KEY: KEY,
        TEMPS_TOKEN: KEY,
        COPY: `prefix ${KEY}`,
        NO_PROXY: 'internal',
        https_proxy: 'http://corp-proxy.invalid:3128',
        Http_Proxy: 'http://corp-proxy.invalid:3128',
        all_proxy: 'socks5://corp-proxy.invalid:1080',
        no_proxy: '*',
      },
      KEY,
      {
        session_id: 's',
        token: 'tvs_secret',
        expires_at: new Date().toISOString(),
        vault_id: 'v',
        bundle_id: 'b',
        bundle_version: 1,
        proxy: { host: 'h', port: 1, server_name: SERVER_NAME, certificate_pem: '' },
        ca_certificate_pem: '',
        placeholders: [
          { name: 'ANTHROPIC_API_KEY', value: PLACEHOLDER },
          { name: 'CURL_CA_BUNDLE', value: PLACEHOLDER },
          { name: 'NODE_USE_ENV_PROXY', value: PLACEHOLDER },
          { name: 'HTTPS_PROXY', value: PLACEHOLDER },
        ],
        services: [],
      },
      'http://temps:pw@127.0.0.1:1',
      '/tmp/ca.pem',
    )
    const values = Object.values(env).join('\n')
    expect(values).not.toContain(KEY)
    expect(values).not.toContain('tvs_secret')
    expect(env.TEMPS_API_KEY).toBeUndefined()
    expect(env.ANTHROPIC_API_KEY).toBe(PLACEHOLDER)
    // Every proxy variable, in both cases, is the local proxy; only
    // loopback bypasses it, whatever the caller had.
    for (const name of ['HTTPS_PROXY', 'HTTP_PROXY', 'ALL_PROXY']) {
      expect(env[name]).toBe('http://temps:pw@127.0.0.1:1')
      expect(env[name.toLowerCase()]).toBe('http://temps:pw@127.0.0.1:1')
    }
    expect(env.NO_PROXY).toBe('127.0.0.1,localhost,::1')
    expect(env.no_proxy).toBe('127.0.0.1,localhost,::1')
    expect(env.Http_Proxy).toBeUndefined()
    expect(values).not.toContain('corp-proxy')
    // The runner's own variables win over a placeholder of the same name.
    for (const name of ['SSL_CERT_FILE', 'NODE_EXTRA_CA_CERTS', 'REQUESTS_CA_BUNDLE', 'CURL_CA_BUNDLE']) {
      expect(env[name]).toBe('/tmp/ca.pem')
    }
    expect(env.NODE_USE_ENV_PROXY).toBe('1')
  })

  test('never sends the agent key over plain HTTP beyond this machine', async () => {
    let called = false
    const fetchImpl = (async () => {
      called = true
      return new Response('{}')
    }) as unknown as typeof fetch
    for (const url of ['http://temps.example.com', 'http://10.0.0.5:8080', 'ftp://temps.example.com']) {
      expect(() => new AgentSessionApi(url, KEY, fetchImpl)).toThrow(/https:\/\//)
      await expect(
        runUnderVault({ baseUrl: url, apiKey: KEY, command: ['true'], fetchImpl, log: () => {} }),
      ).rejects.toThrow(/Refusing to send the agent key/)
    }
    expect(called).toBe(false)
    for (const url of [
      'https://temps.example.com',
      'http://localhost:8080',
      'http://127.0.0.1:8080',
      'http://[::1]:8080',
    ]) {
      expect(() => new AgentSessionApi(url, KEY, fetchImpl)).not.toThrow()
    }
  })

  test('starts no session when its temporary directory cannot be made', async () => {
    let called = false
    const fetchImpl = (async () => {
      called = true
      return new Response('{}')
    }) as unknown as typeof fetch
    await expect(
      runUnderVault({
        baseUrl: 'http://127.0.0.1:9',
        apiKey: KEY,
        command: ['true'],
        fetchImpl,
        log: () => {},
        tempRoot: join(scratch, 'missing', 'deeper'),
      }),
    ).rejects.toThrow()
    expect(called).toBe(false)
  })

  test('normalizes the console URL', () => {
    expect(normalizeBaseUrl('https://temps.example.com/api/')).toBe('https://temps.example.com')
    expect(normalizeBaseUrl('https://temps.example.com')).toBe('https://temps.example.com')
  })

  test.skipIf(!withOpenssl())('relays the command through Temps with the session token, and ends the session', async () => {
    const temps = await fakeTemps()
    try {
      const out = join(scratch, 'relay.json')
      const code = await runUnderVault({
        baseUrl: temps.url,
        apiKey: KEY,
        command: [process.execPath, agentScript(scratch, 0), out],
        env: ['EXTRA_TOKEN'],
        // A proxy the caller already had, which no_proxy=* would bypass.
        parentEnv: {
          ...process.env,
          TEMPS_API_KEY: KEY,
          https_proxy: 'http://corp-proxy.invalid:3128',
          no_proxy: '*',
        },
        stdio: 'ignore',
        log: () => {},
      })
      expect(code).toBe(7)
      const seen = JSON.parse(readFileSync(out, 'utf8')) as {
        env: Record<string, string>
        echoed: string
        ca: string
      }
      // The child: placeholders, the proxy and the CA; never the key or token.
      const values = JSON.stringify(seen.env)
      expect(values).not.toContain(KEY)
      expect(values).not.toContain('tvs_token_')
      expect(seen.env.ANTHROPIC_API_KEY).toBe(PLACEHOLDER)
      expect(seen.env.EXTRA_TOKEN).toBe(PLACEHOLDER)
      expect(seen.env.no_proxy).toBe('127.0.0.1,localhost,::1')
      expect(seen.ca).toContain(certificate!.cert.trim())
      expect(existsSync(seen.env.SSL_CERT_FILE ?? '')).toBe(false)
      // The tunnel reached the listener, with the token and not the password.
      expect(seen.echoed).toBe('HTTP/1.1 200 OK\r\n\r\nping')
      expect(temps.heads).toHaveLength(1)
      expect(temps.heads[0]).toStartWith('CONNECT api.example.com:443 HTTP/1.1\r\n')
      expect(temps.heads[0]).toContain('Proxy-Authorization: Bearer tvs_token_1\r\n')
      expect(temps.heads[0]).not.toContain('Basic')
      expect(temps.calls).toEqual([
        `POST /api/vault-agent/sessions Bearer ${KEY}`,
        `DELETE /api/vault-agent/sessions/session_1 Bearer ${KEY}`,
      ])
    } finally {
      temps.close()
    }
  })

  test.skipIf(!withOpenssl())('renews at three quarters of the lifetime and ends both sessions', async () => {
    const temps = await fakeTemps()
    temps.lifetimeMs = 2_000
    try {
      const code = await runUnderVault({
        baseUrl: temps.url,
        apiKey: KEY,
        command: [process.execPath, agentScript(scratch, 2_200), join(scratch, 'renew.json')],
        stdio: 'ignore',
        log: () => {},
      })
      expect(code).toBe(7)
      expect(temps.calls.map((call) => call.split(' ').slice(0, 2).join(' '))).toEqual([
        'POST /api/vault-agent/sessions',
        'POST /api/vault-agent/sessions/session_1/renew',
        'DELETE /api/vault-agent/sessions/session_1',
        'DELETE /api/vault-agent/sessions/session_2',
      ])
    } finally {
      temps.close()
    }
  })

  test.skipIf(!withOpenssl())('ends only the sessions still live after many renewals', async () => {
    const temps = await fakeTemps()
    temps.lifetimeMs = 400
    try {
      const code = await runUnderVault({
        baseUrl: temps.url,
        apiKey: KEY,
        command: [process.execPath, agentScript(scratch, 2_500), join(scratch, 'renewals.json')],
        stdio: 'ignore',
        log: () => {},
      })
      expect(code).toBe(7)
      const renewals = temps.calls.filter((call) => call.includes('/renew'))
      expect(renewals.length).toBeGreaterThanOrEqual(4)
      // Each renewal ended the session the renewed one replaced, so only the
      // last two can still be live.
      const last = renewals.length + 1
      const ends = temps.calls
        .filter((call) => call.startsWith('DELETE'))
        .map((call) => call.split(' ')[1])
        .sort()
      expect(ends).toEqual(
        [`/api/vault-agent/sessions/session_${last - 1}`, `/api/vault-agent/sessions/session_${last}`].sort(),
      )
    } finally {
      temps.close()
    }
  })

  test.skipIf(!withOpenssl())('ends a renewed session whose CA file could not be written', async () => {
    const temps = await fakeTemps()
    temps.lifetimeMs = 1_000
    temps.renewCa = 'the CA of a restarted Temps'
    // The first immediate end fails, so that session is left to the exit.
    temps.endFailures = 1
    const root = mkdtempSync(join(scratch, 'ca-root-'))
    const out = join(scratch, 'ca-write.json')
    // Once the command has read its CA file, a directory takes its place,
    // so writing a renewed session's CA fails.
    const blocker = setInterval(() => {
      if (!existsSync(out)) return
      for (const entry of readdirSync(root)) {
        const ca = join(root, entry, 'ca.pem')
        if (existsSync(ca) && !readdirSafe(ca)) {
          rmSync(ca)
          mkdirSync(ca)
        }
      }
    }, 5)
    try {
      const code = await runUnderVault({
        baseUrl: temps.url,
        apiKey: KEY,
        command: [process.execPath, agentScript(scratch, 1_600), out],
        stdio: 'ignore',
        log: () => {},
        tempRoot: root,
      })
      expect(code).toBe(7)
      const renewals = temps.calls.filter((call) => call.includes('/renew'))
      expect(renewals.length).toBeGreaterThanOrEqual(2)
      // No renewal was adopted, so every replacement was refused a CA file;
      // each is ended, the one whose first end failed again on exit.
      expect(renewals.every((call) => call.includes('/session_1/renew'))).toBe(true)
      const ends = temps.calls.filter((call) => call.startsWith('DELETE')).map((call) => call.split(' ')[1])
      for (let n = 2; n <= renewals.length + 1; n++) {
        expect(ends).toContain(`/api/vault-agent/sessions/session_${n}`)
      }
      expect(ends.filter((path) => path === '/api/vault-agent/sessions/session_2')).toHaveLength(2)
      expect(ends).toContain('/api/vault-agent/sessions/session_1')
    } finally {
      clearInterval(blocker)
      temps.close()
    }
  })

  test.skipIf(!withOpenssl())('stops renewing once the key is revoked', async () => {
    const temps = await fakeTemps()
    temps.lifetimeMs = 1_000
    temps.renewStatus = 403
    const logged: string[] = []
    try {
      await runUnderVault({
        baseUrl: temps.url,
        apiKey: KEY,
        command: [process.execPath, agentScript(scratch, 1_500), join(scratch, 'revoked.json')],
        stdio: 'ignore',
        log: (message) => logged.push(message),
      })
      const renewals = temps.calls.filter((call) => call.includes('/renew'))
      expect(renewals).toHaveLength(1)
      expect(logged.join('\n')).toContain('revoked or expired')
      // Revoking the key ended the session: ending it again is not a failure.
      expect(logged.join('\n')).not.toContain('could not end')
    } finally {
      temps.close()
    }
  })

  test.skipIf(!withOpenssl())('ends the session when interrupted', async () => {
    const temps = await fakeTemps()
    try {
      const controller = new AbortController()
      setTimeout(() => controller.abort(), 1_000)
      const code = await runUnderVault({
        baseUrl: temps.url,
        apiKey: KEY,
        command: [process.execPath, agentScript(scratch, 30_000), join(scratch, 'interrupt.json')],
        stdio: 'ignore',
        signal: controller.signal,
        log: () => {},
      })
      expect(code).toBe(143)
      expect(temps.calls.at(-1)).toStartWith('DELETE /api/vault-agent/sessions/session_1')
    } finally {
      temps.close()
    }
  })
  test.skipIf(!withOpenssl())('retries a renewal refused for a reason that clears', async () => {
    const temps = await fakeTemps()
    temps.lifetimeMs = 2_000
    temps.renewQueue.push({ status: 409, title: 'Agent key has too many live sessions' })
    const logged: string[] = []
    try {
      const code = await runUnderVault({
        baseUrl: temps.url,
        apiKey: KEY,
        command: [process.execPath, agentScript(scratch, 2_200), join(scratch, 'retry.json')],
        stdio: 'ignore',
        log: (message) => logged.push(message),
      })
      expect(code).toBe(7)
      expect(temps.calls.map((call) => call.split(' ').slice(0, 2).join(' '))).toEqual([
        'POST /api/vault-agent/sessions',
        'POST /api/vault-agent/sessions/session_1/renew',
        'POST /api/vault-agent/sessions/session_1/renew',
        'DELETE /api/vault-agent/sessions/session_1',
        'DELETE /api/vault-agent/sessions/session_2',
      ])
      expect(logged.join('\n')).toContain('renewal failed, retrying')
    } finally {
      temps.close()
    }
  })

  test.skipIf(!withOpenssl())('one interrupt delivered twice lets the command stop on its own', async () => {
    const temps = await fakeTemps()
    const out = join(scratch, 'trapped.log')
    const agent = join(scratch, 'trap-agent.ts')
    writeFileSync(
      agent,
      `
import { appendFileSync } from 'node:fs'
process.on('SIGINT', () => {
  appendFileSync(${JSON.stringify(out)}, 'SIGINT\\n')
  setTimeout(() => { appendFileSync(${JSON.stringify(out)}, 'cleaned\\n'); process.exit(0) }, 300)
})
setInterval(() => {}, 1000)
`,
    )
    try {
      setTimeout(() => {
        // The same interrupt twice, as when a dependency re-raises it.
        process.kill(process.pid, 'SIGINT')
        process.kill(process.pid, 'SIGINT')
      }, 1_000)
      const code = await runUnderVault({
        baseUrl: temps.url,
        apiKey: KEY,
        command: [process.execPath, agent],
        stdio: 'ignore',
        log: () => {},
      })
      expect(code).toBe(0)
      expect(readFileSync(out, 'utf8')).toBe('SIGINT\ncleaned\n')
      expect(temps.calls.at(-1)).toStartWith('DELETE /api/vault-agent/sessions/session_1')
    } finally {
      temps.close()
    }
  })

  test('exits as soon as the command does', () => {
    const script = join(scratch, 'quick-exit.ts')
    const session = {
      session_id: 'session_1',
      token: 'tvs_token_1',
      expires_at: new Date(Date.now() + 600_000).toISOString(),
      vault_id: 'vault_test',
      bundle_id: 'bundle_test',
      bundle_version: 1,
      proxy: { host: '127.0.0.1', port: 9, server_name: SERVER_NAME, certificate_pem: 'unused' },
      ca_certificate_pem: 'unused',
      placeholders: [],
      services: [],
    }
    writeFileSync(
      script,
      `
import { runUnderVault } from ${JSON.stringify(join(import.meta.dir, 'run.ts'))}
const session = ${JSON.stringify(session)}
const fetchImpl = async (_url, init) =>
  init.method === 'DELETE' ? new Response(null, { status: 204 }) : Response.json(session, { status: 201 })
process.exitCode = await runUnderVault({
  baseUrl: 'http://127.0.0.1:9',
  apiKey: ${JSON.stringify(KEY)},
  command: ['true'],
  stdio: 'ignore',
  fetchImpl,
  log: () => {},
})
`,
    )
    const started = Date.now()
    const result = spawnSync(process.execPath, [script], { encoding: 'utf8', timeout: 20_000 })
    expect(result.stderr).toBe('')
    expect(result.status).toBe(0)
    expect(Date.now() - started).toBeLessThan(3_000)
  })
})

describe('ending sessions', () => {
  test('sends at most END_CONCURRENCY ends at once and reports a failed one', async () => {
    let inFlight = 0
    let most = 0
    const ended: string[] = []
    const ids = Array.from({ length: 10 }, (_, i) => `session_${i}`)
    const ok = await endSessions(ids, async (id) => {
      inFlight += 1
      most = Math.max(most, inFlight)
      await Bun.sleep(5)
      inFlight -= 1
      if (id === 'session_3') throw new Error('unavailable')
      ended.push(id)
    })
    expect(most).toBe(END_CONCURRENCY)
    expect(ok).toBe(false)
    expect(ended.sort()).toEqual(ids.filter((id) => id !== 'session_3').sort())
    expect(await endSessions([], async () => {})).toBe(true)
  })
})

describe('interrupts', () => {
  test('pass the first on, ignore a duplicate, force on a quick second, pass a late one on', () => {
    expect(interruptAction(undefined, 1_000)).toBe('forward')
    expect(interruptAction(1_000, 1_000)).toBe('ignore')
    expect(interruptAction(1_000, 1_000 + DUPLICATE_SIGNAL_MS - 1)).toBe('ignore')
    expect(interruptAction(1_000, 1_000 + DUPLICATE_SIGNAL_MS)).toBe('kill')
    expect(interruptAction(1_000, 1_000 + FORCE_WINDOW_MS)).toBe('forward')
  })
})

describe('renewal refusals', () => {
  test('only a revoked key, a missing session or an ended one stop renewing', () => {
    expect(renewalRefused(new AgentApiError('x', 401))).toBe(true)
    expect(renewalRefused(new AgentApiError('x', 403))).toBe(true)
    expect(renewalRefused(new AgentApiError('x', 404))).toBe(true)
    expect(renewalRefused(new AgentApiError('x', 409, 'Agent session has ended'))).toBe(true)
    expect(renewalRefused(new AgentApiError('x', 409, 'Agent key has too many live sessions'))).toBe(false)
    expect(renewalRefused(new AgentApiError('x', 503, 'Agent proxy is full'))).toBe(false)
    expect(renewalRefused(new TypeError('fetch failed'))).toBe(false)
  })
})
