// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps vault run -- <command>` (ADR-132 §3): runs an agent whose HTTPS
 * requests reach a vault's services through Temps, while the agent holds
 * only placeholders.
 *
 * 1. Starts an agent session with the agent key (`TEMPS_API_KEY=tkv_...`).
 * 2. Opens a local proxy on 127.0.0.1 with a password made up for this run.
 * 3. Starts the command with HTTPS_PROXY, HTTP_PROXY and ALL_PROXY (in both
 *    cases) set to it and NO_PROXY set to loopback only, replacing any the
 *    caller had, a CA file (system roots plus the Temps CA), the session's
 *    placeholders, and without the key.
 * 4. Renews the session at three quarters of its lifetime, and ends the
 *    sessions still live (at most two) when the command exits or is
 *    interrupted.
 */

import type { Command } from 'commander'
import { spawn, type StdioOptions } from 'node:child_process'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import tls from 'node:tls'
import type { AgentSessionResponse } from '../../api/types.gen.js'
import { credentials, getApiUrl } from '../../config/store.js'
import { topGroup } from '../../lib/endpoint.js'
import { startLocalProxy, type LocalProxy, type RelayTarget } from './agent-proxy.js'

export const AGENT_KEY_PREFIX = 'tkv_'
/** Renew when this fraction of a session's lifetime has passed. */
export const RENEW_AT = 0.75
/** Variables that carry a Temps credential; the command never gets them. */
const CREDENTIAL_ENV = ['TEMPS_API_KEY', 'TEMPS_TOKEN', 'TEMPS_API_TOKEN']
/** How long ending the sessions may take once the command exits. */
const END_TIMEOUT_MS = 5_000
/** At most this many session ends are sent at once. */
export const END_CONCURRENCY = 4

/** Signals this close together are one interrupt delivered twice. */
export const DUPLICATE_SIGNAL_MS = 500
/** A second interrupt this soon after the first one kills the command. */
export const FORCE_WINDOW_MS = 3_000

/**
 * What an interrupt does to the command. The first one is passed on. The
 * same interrupt delivered twice (the terminal signals the whole process
 * group, and a dependency re-raises the signal it caught) is ignored. A
 * second Ctrl+C within a few seconds forces the command to stop. A later
 * one is passed on again, so a command that handles Ctrl+C itself (a REPL
 * cancelling a line) keeps doing so for its whole run.
 */
export function interruptAction(
  previousAt: number | undefined,
  now: number,
): 'forward' | 'ignore' | 'kill' {
  if (previousAt === undefined) return 'forward'
  const gap = now - previousAt
  if (gap < DUPLICATE_SIGNAL_MS) return 'ignore'
  return gap < FORCE_WINDOW_MS ? 'kill' : 'forward'
}

/** The problem title Temps answers a renewal of an ended session with. */
const SESSION_ENDED_TITLE = 'Agent session has ended'

/**
 * A renewal Temps will never accept: the key is revoked or expired (401,
 * 403), the session or key is gone (404), or the session ended. Anything
 * else (a full proxy, the per-key session cap, a disabled service, a
 * network error) can clear, so renewal is retried until the session ends.
 */
export function renewalRefused(error: unknown): boolean {
  if (!(error instanceof AgentApiError)) return false
  if ([401, 403, 404].includes(error.status)) return true
  return error.status === 409 && error.title === SESSION_ENDED_TITLE
}

export class AgentApiError extends Error {
  constructor(
    message: string,
    readonly status: number,
    readonly title?: string,
  ) {
    super(message)
    this.name = 'AgentApiError'
  }
}

/** Hosts plain HTTP may reach: the agent key never leaves this machine. */
function isLoopbackHost(hostname: string): boolean {
  const host = hostname.replace(/^\[|\]$/g, '').toLowerCase()
  return host === 'localhost' || host === '::1' || /^127(\.\d{1,3}){3}$/.test(host)
}

/**
 * Refuses a console URL the agent key would cross the network in clear to:
 * HTTPS, or plain HTTP to this machine only (local development).
 */
export function assertKeySafeBaseUrl(baseUrl: string): void {
  let url: URL
  try {
    url = new URL(baseUrl)
  } catch {
    throw new Error(`The Temps URL ${JSON.stringify(baseUrl)} is not a valid URL`)
  }
  if (url.protocol === 'https:') return
  if (url.protocol === 'http:' && isLoopbackHost(url.hostname)) return
  throw new Error(
    `Refusing to send the agent key to ${url.origin}: use an https:// Temps URL (plain http:// is accepted only for localhost)`,
  )
}

/** The three session endpoints, called with the agent key. */
export class AgentSessionApi {
  constructor(
    private readonly baseUrl: string,
    private readonly apiKey: string,
    private readonly fetchImpl: typeof fetch = fetch,
  ) {
    assertKeySafeBaseUrl(baseUrl)
  }

  start(env: string[]): Promise<AgentSessionResponse> {
    return this.call('POST', '/vault-agent/sessions', { env })
  }

  renew(sessionId: string, env: string[]): Promise<AgentSessionResponse> {
    return this.call('POST', `/vault-agent/sessions/${encodeURIComponent(sessionId)}/renew`, {
      env,
    })
  }

  /**
   * Ends a session. A key that is no longer accepted (401, 403) or a
   * session that is gone (404) has nothing left to end: revoking or expiring
   * the key ended its sessions.
   */
  async end(sessionId: string): Promise<void> {
    try {
      await this.call('DELETE', `/vault-agent/sessions/${encodeURIComponent(sessionId)}`)
    } catch (error) {
      if (error instanceof AgentApiError && [401, 403, 404].includes(error.status)) return
      throw error
    }
  }

  private async call<T>(method: string, path: string, body?: unknown): Promise<T> {
    const response = await this.fetchImpl(`${this.baseUrl}/api${path}`, {
      method,
      headers: {
        Authorization: `Bearer ${this.apiKey}`,
        ...(body === undefined ? {} : { 'Content-Type': 'application/json' }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(30_000),
    })
    const text = await response.text()
    if (!response.ok) {
      let detail = text.slice(0, 300)
      let title: string | undefined
      try {
        const problem = JSON.parse(text) as { detail?: string; title?: string }
        title = problem.title
        detail = problem.detail ?? problem.title ?? detail
      } catch {
        // Not problem+json: keep the excerpt.
      }
      throw new AgentApiError(
        `${method} ${path} failed (${response.status}): ${detail}`,
        response.status,
        title,
      )
    }
    return (text ? JSON.parse(text) : undefined) as T
  }
}

/** The address of the Temps console the key belongs to, without `/api`. */
export function normalizeBaseUrl(url: string): string {
  return url.replace(/\/+$/, '').replace(/\/api$/, '')
}

/** Proxy variables a tool may read, in either case. All are replaced. */
const PROXY_ENV = ['HTTPS_PROXY', 'HTTP_PROXY', 'ALL_PROXY', 'NO_PROXY']
/** What bypasses the local proxy: loopback only, whatever the caller had. */
export const NO_PROXY_HOSTS = '127.0.0.1,localhost,::1'

/** The command's environment: the caller's, without Temps credentials, plus the vault's. */
export function childEnvironment(
  base: NodeJS.ProcessEnv,
  apiKey: string,
  session: AgentSessionResponse,
  proxyUrl: string,
  caFile: string,
): NodeJS.ProcessEnv {
  const env: NodeJS.ProcessEnv = {}
  for (const [name, value] of Object.entries(base)) {
    if (CREDENTIAL_ENV.includes(name) || value === undefined) continue
    // The key under any other name stays out too.
    if (value.includes(apiKey)) continue
    // An inherited proxy (a lowercase https_proxy, or no_proxy=*) would
    // send the command's requests around the vault; every spelling goes.
    if (PROXY_ENV.includes(name.toUpperCase())) continue
    env[name] = value
  }
  // Placeholders first: what follows is the runner's own, and wins over a
  // placeholder of the same name from an older Temps.
  for (const placeholder of session.placeholders) {
    env[placeholder.name] = placeholder.value
  }
  for (const name of ['HTTPS_PROXY', 'HTTP_PROXY', 'ALL_PROXY']) {
    env[name] = proxyUrl
    env[name.toLowerCase()] = proxyUrl
  }
  Object.assign(env, {
    NO_PROXY: NO_PROXY_HOSTS,
    no_proxy: NO_PROXY_HOSTS,
    // Node 24+ reads HTTPS_PROXY for fetch only with this set.
    NODE_USE_ENV_PROXY: '1',
    SSL_CERT_FILE: caFile,
    NODE_EXTRA_CA_CERTS: caFile,
    REQUESTS_CA_BUNDLE: caFile,
    CURL_CA_BUNDLE: caFile,
  })
  return env
}

function relayTarget(session: AgentSessionResponse): RelayTarget {
  return {
    host: session.proxy.host,
    port: session.proxy.port,
    serverName: session.proxy.server_name,
    certificatePem: session.proxy.certificate_pem,
    token: session.token,
  }
}

async function writeCaFile(path: string, session: AgentSessionResponse): Promise<void> {
  const roots = tls.rootCertificates.join('\n')
  await writeFile(path, `${roots}\n${session.ca_certificate_pem}`, { mode: 0o600 })
}

export interface RunOptions {
  baseUrl: string
  apiKey: string
  command: string[]
  env?: string[]
  /** The caller's environment, passed on to the command without credentials. */
  parentEnv?: NodeJS.ProcessEnv
  stdio?: StdioOptions
  /** Aborting it interrupts the command, as Ctrl+C does. */
  signal?: AbortSignal
  fetchImpl?: typeof fetch
  log?: (message: string) => void
  /** Where the session's temporary directory is made (default: the OS's). */
  tempRoot?: string
}

/**
 * Ends these sessions, at most `limit` requests at a time. Resolves true
 * when every end succeeded.
 */
export async function endSessions(
  sessionIds: readonly string[],
  end: (sessionId: string) => Promise<void>,
  limit = END_CONCURRENCY,
): Promise<boolean> {
  let next = 0
  let ended = true
  const worker = async () => {
    while (next < sessionIds.length) {
      const sessionId = sessionIds[next++]!
      try {
        await end(sessionId)
      } catch {
        ended = false
      }
    }
  }
  await Promise.all(Array.from({ length: Math.min(limit, sessionIds.length) }, worker))
  return ended
}

/** Runs the command under the vault and returns its exit code. */
export async function runUnderVault(options: RunOptions): Promise<number> {
  const log = options.log ?? ((message: string) => process.stderr.write(`${message}\n`))
  if (!options.apiKey.startsWith(AGENT_KEY_PREFIX)) {
    throw new Error(
      'TEMPS_API_KEY must be an agent key (tkv_...). Issue one in the console: API keys, New key, Agent vault access.',
    )
  }
  const [program, ...args] = options.command
  if (!program) throw new Error('Give the command to run after --, for example: temps vault run -- claude')
  const env = options.env ?? []
  const api = new AgentSessionApi(options.baseUrl, options.apiKey, options.fetchImpl)

  // The directory first: a session is started only once nothing between
  // it and the cleanup below can fail.
  const directory = await mkdtemp(join(options.tempRoot ?? tmpdir(), 'temps-vault-'))
  let current: AgentSessionResponse
  try {
    current = await api.start(env)
  } catch (error) {
    await rm(directory, { recursive: true, force: true })
    throw error
  }
  // The sessions that may still be live, to end on exit. Renewing a
  // session ends the one it replaced, so this is the current session and,
  // once renewed, the one before it: never more than two.
  let live = [current]
  // Replacements that could not be adopted and whose end failed.
  const stranded: string[] = []
  const caFile = join(directory, 'ca.pem')
  let proxy: LocalProxy | undefined
  let renewal: ReturnType<typeof setTimeout> | undefined
  let stopped = false
  try {
    await writeCaFile(caFile, current)
    proxy = await startLocalProxy(() => relayTarget(current))
    const names = current.services.map((service) => service.name).join(', ')
    log(
      `temps vault run: session ${current.session_id} for ${names}, renewing before ${current.expires_at}`,
    )

    const child = spawn(program, args, {
      env: childEnvironment(options.parentEnv ?? process.env, options.apiKey, current, proxy.url, caFile),
      stdio: options.stdio ?? 'inherit',
    })

    const schedule = (delayMs: number) => {
      if (stopped) return
      renewal = setTimeout(renew, Math.max(0, delayMs))
    }
    const lifetime = (session: AgentSessionResponse) =>
      new Date(session.expires_at).getTime() - Date.now()
    const renew = async () => {
      let next: AgentSessionResponse | undefined
      try {
        next = await api.renew(current.session_id, env)
        if (stopped) {
          await api.end(next.session_id).catch(() => undefined)
          return
        }
        if (next.ca_certificate_pem !== current.ca_certificate_pem) {
          await writeCaFile(caFile, next)
          log('temps vault run: Temps restarted; restart the command if its HTTPS requests fail')
        }
        live = [current, next]
        current = next
        schedule(lifetime(current) * RENEW_AT)
      } catch (error) {
        // A replacement that could not be adopted (its CA file was not
        // written) is ended now, or on exit if that fails: the retry renews
        // the current session again. The server keeps one replacement per
        // session, so the retry also ends a replacement whose response was
        // lost, besides the session the renewed one replaced.
        if (next && next !== current) {
          const abandoned = next.session_id
          await api.end(abandoned).catch(() => {
            stranded.push(abandoned)
          })
        }
        const remaining = lifetime(current)
        if (renewalRefused(error) || remaining <= 0) {
          log(
            `temps vault run: cannot renew the session (${error instanceof Error ? error.message : String(error)}); it ends at ${current.expires_at}`,
          )
          return
        }
        log(`temps vault run: renewal failed, retrying: ${error instanceof Error ? error.message : String(error)}`)
        schedule(Math.min(30_000, remaining / 4))
      }
    }
    schedule(lifetime(current) * RENEW_AT)

    let interruptedAt: number | undefined
    const interrupt = (signal: NodeJS.Signals) => {
      const now = Date.now()
      const action = interruptAction(interruptedAt, now)
      if (action === 'ignore') return
      interruptedAt = now
      child.kill(action === 'kill' ? 'SIGKILL' : signal)
    }
    const onSigint = () => interrupt('SIGINT')
    const onSigterm = () => interrupt('SIGTERM')
    const onAbort = () => interrupt('SIGTERM')
    process.on('SIGINT', onSigint)
    process.on('SIGTERM', onSigterm)
    options.signal?.addEventListener('abort', onAbort, { once: true })
    try {
      return await new Promise<number>((resolve, reject) => {
        child.once('error', reject)
        child.once('exit', (code, signal) => {
          if (code !== null) resolve(code)
          else resolve(128 + (signal === 'SIGKILL' ? 9 : signal === 'SIGTERM' ? 15 : 2))
        })
      })
    } finally {
      process.off('SIGINT', onSigint)
      process.off('SIGTERM', onSigterm)
      options.signal?.removeEventListener('abort', onAbort)
    }
  } finally {
    stopped = true
    if (renewal) clearTimeout(renewal)
    await proxy?.close()
    const ending = endSessions(
      [...live.map((session) => session.session_id), ...stranded],
      (sessionId) => api.end(sessionId),
    )
    let giveUp: ReturnType<typeof setTimeout> | undefined
    const ended = await Promise.race([
      ending,
      new Promise<boolean>((resolve) => {
        giveUp = setTimeout(() => resolve(false), END_TIMEOUT_MS)
      }),
    ])
    // A pending timer would keep the process alive after the command exited.
    clearTimeout(giveUp)
    if (!ended) log('temps vault run: could not end every session; they expire on their own')
    await rm(directory, { recursive: true, force: true })
  }
}

export function registerVaultRunCommand(program: Command): void {
  const vault = topGroup(program, 'vault', 'Access vaults, the services they hold and their sessions')
  vault
    .command('run')
    .description(
      'Run a command (a coding agent) whose HTTPS requests reach your vault services through Temps, without it holding any key',
    )
    .argument('<command...>', 'The command to run, after --')
    .option('--env <names...>', 'Also set these variables to the placeholder value')
    .option('-u, --url <url>', 'Your Temps console URL (default: TEMPS_URL, TEMPS_API_URL or the active context)')
    .option('--json', 'Write status lines as JSON objects on stderr (the command keeps stdout)')
    .addHelpText(
      'after',
      `
Needs an agent key (tkv_...) in TEMPS_API_KEY: issue one in the console under
API keys, New key, Agent vault access.

  TEMPS_URL=https://temps.example.com TEMPS_API_KEY=tkv_... temps vault run -- claude

The command sees placeholder credentials (ANTHROPIC_API_KEY=...) and an HTTPS
proxy on 127.0.0.1; Temps puts the real credential in each allowed request.
The agent key and the session token never reach the command.`,
    )
    .action(async (command: string[], options: { env?: string[]; url?: string; json?: boolean }) => {
      const apiKey = process.env.TEMPS_API_KEY || (await credentials.getApiKey())
      if (!apiKey) {
        throw new Error('Set TEMPS_API_KEY to an agent key (tkv_...)')
      }
      // The ADR's documented variable first, then the CLI's own settings.
      const url = options.url ?? process.env.TEMPS_URL ?? getApiUrl()
      if (!url) throw new Error('Set TEMPS_URL to your Temps console URL')
      process.exitCode = await runUnderVault({
        baseUrl: normalizeBaseUrl(url),
        apiKey,
        command,
        env: options.env,
        log: options.json
          ? (message) => process.stderr.write(`${JSON.stringify({ message })}\n`)
          : undefined,
      })
    })
}
