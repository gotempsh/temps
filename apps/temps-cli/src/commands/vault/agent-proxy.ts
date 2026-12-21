// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The local proxy of `temps vault run` (ADR-132 §3).
 *
 * It listens on 127.0.0.1 with a password made up for this run, accepts only
 * `CONNECT` (HTTPS) from the agent, and relays each tunnel over TLS to the
 * Temps agent proxy listener, whose certificate the session pinned. On the
 * way it replaces the agent's `Proxy-Authorization` (the local password)
 * with the session token, so the agent never holds the token and Temps
 * never sees the password. After the head, bytes are relayed untouched: the
 * agent's TLS runs end to end with the Temps data plane, which swaps the
 * placeholder for the real credential.
 */

import net from 'node:net'
import tls from 'node:tls'
import { randomBytes, timingSafeEqual } from 'node:crypto'

/** Longest request head read from the agent before it is refused. */
export const MAX_HEAD_BYTES = 16 * 1024
/** Time the agent has to send its request head. */
export const HEAD_TIMEOUT_MS = 10_000
/** Time a tunnel to the Temps listener has to connect. */
export const CONNECT_TIMEOUT_MS = 15_000
/**
 * Connections to Temps still in their handshake at once. Temps keeps 8
 * places per source address for connections it has not yet authorized and
 * closes any more, so a burst of parallel requests waits here instead.
 */
export const MAX_PARALLEL_HANDSHAKES = 8
/**
 * How long a connection whose head has been sent keeps its handshake place
 * without a reply. Temps frees its own place once it has authorized the head,
 * which is quick, but a CONNECT to a host with no rule is answered only after
 * DNS resolves, so the reply can come much later.
 */
export const HANDSHAKE_HOLD_MS = 1_000
/** Connection attempts to Temps after the first, before answering 502. */
export const CONNECT_RETRIES = 4
/** The wait before the first retry; it doubles each time, with jitter. */
export const CONNECT_RETRY_MS = 100
/** How long a tunnel Temps ended cleanly waits for the agent to close its side. */
export const CLOSE_LINGER_MS = 5_000
/** The user name in the proxy URL; only the password is checked. */
export const PROXY_USER = 'temps'

/** Where and how to reach the Temps listener for one session. */
export interface RelayTarget {
  host: string
  port: number
  serverName: string
  certificatePem: string
  token: string
}

export interface LocalProxy {
  port: number
  /** `http://temps:<password>@127.0.0.1:<port>`, for HTTPS_PROXY. */
  url: string
  /** Agent connections still open. */
  connections(): number
  close(): Promise<void>
}

/**
 * Starts the proxy. `target` is read per connection, so a renewed session
 * serves new tunnels while open ones keep the session they started with.
 */
export async function startLocalProxy(
  target: () => RelayTarget | undefined,
  password = randomBytes(24).toString('base64url'),
): Promise<LocalProxy> {
  const sockets = new Set<net.Socket>()
  const handshakes = new Slots(MAX_PARALLEL_HANDSHAKES)
  const server = net.createServer((socket) => {
    sockets.add(socket)
    socket.once('close', () => sockets.delete(socket))
    acceptHead(socket, password, target, handshakes)
  })
  await new Promise<void>((resolve, reject) => {
    server.once('error', reject)
    server.listen(0, '127.0.0.1', () => {
      server.off('error', reject)
      resolve()
    })
  })
  const address = server.address()
  if (!address || typeof address === 'string') {
    server.close()
    throw new Error('The local vault proxy did not get a port')
  }
  return {
    port: address.port,
    url: `http://${PROXY_USER}:${encodeURIComponent(password)}@127.0.0.1:${address.port}`,
    connections: () => sockets.size,
    close: () =>
      new Promise<void>((resolve) => {
        for (const socket of sockets) socket.destroy()
        server.close(() => resolve())
      }),
  }
}

interface Waiter {
  start: () => void
  timer: ReturnType<typeof setTimeout>
}

/** A fixed number of places, handed out in arrival order. */
export class Slots {
  private readonly waiting: Waiter[] = []
  private free: number

  constructor(places: number) {
    this.free = places
  }

  /**
   * Runs `start` once a place is free; it must call `release` exactly once.
   * If no place frees up within `deadlineMs`, it gives up waiting and runs
   * `expired` instead, so a stalled Temps cannot hold a growing queue.
   */
  acquire(start: () => void, deadlineMs: number, expired: () => void): void {
    if (this.free > 0) {
      this.free -= 1
      start()
      return
    }
    const waiter: Waiter = {
      start,
      timer: setTimeout(() => {
        const index = this.waiting.indexOf(waiter)
        if (index === -1) return
        this.waiting.splice(index, 1)
        expired()
      }, deadlineMs),
    }
    this.waiting.push(waiter)
  }

  release(): void {
    const next = this.waiting.shift()
    if (next) {
      clearTimeout(next.timer)
      next.start()
    } else {
      this.free += 1
    }
  }
}

function acceptHead(
  socket: net.Socket,
  password: string,
  target: () => RelayTarget | undefined,
  handshakes: Slots,
): void {
  let buffered = Buffer.alloc(0)
  const timer = setTimeout(() => socket.destroy(), HEAD_TIMEOUT_MS)
  const onData = (chunk: Buffer) => {
    buffered = Buffer.concat([buffered, chunk])
    const end = buffered.indexOf('\r\n\r\n')
    if (end === -1) {
      if (buffered.length > MAX_HEAD_BYTES) {
        finish()
        reply(socket, 431, 'Request Header Fields Too Large', 'The request head is too long.')
      }
      return
    }
    finish()
    const head = buffered.subarray(0, end + 4).toString('latin1')
    const rest = buffered.subarray(end + 4)
    const decision = authorize(head, password)
    if (decision.status !== 0) {
      reply(socket, decision.status, decision.reason, decision.message, decision.headers)
      return
    }
    const current = target()
    if (!current) {
      reply(socket, 503, 'Service Unavailable', 'The vault session has ended.')
      return
    }
    relay(socket, forwardedHead(decision.lines, current.token), rest, current, handshakes)
  }
  const finish = () => {
    clearTimeout(timer)
    socket.off('data', onData)
    socket.pause()
  }
  socket.on('data', onData)
  socket.on('error', () => socket.destroy())
}

type Decision =
  | { status: 0; lines: string[] }
  | {
      status: 405 | 407
      reason: string
      message: string
      headers?: Record<string, string>
    }

/**
 * Checks the agent's request head: a `CONNECT` carrying this run's password,
 * exactly once. Returns the head's lines when it may pass.
 */
export function authorize(head: string, password: string): Decision {
  const lines = head.split('\r\n').filter((line) => line.length > 0)
  const [method] = (lines[0] ?? '').split(' ')
  if (method !== 'CONNECT') {
    return {
      status: 405,
      reason: 'Method Not Allowed',
      message:
        'temps vault run relays HTTPS only; plain HTTP requests do not go through the vault.',
    }
  }
  const credentials = lines
    .slice(1)
    .filter((line) => headerName(line) === 'proxy-authorization')
    .map((line) => line.slice(line.indexOf(':') + 1).trim())
  const [credential] = credentials
  if (credentials.length !== 1 || credential === undefined || !matchesPassword(credential, password)) {
    return {
      status: 407,
      reason: 'Proxy Authentication Required',
      message: 'This proxy takes only the command temps vault run started.',
      headers: { 'Proxy-Authenticate': 'Basic realm="temps-vault-run"' },
    }
  }
  return { status: 0, lines }
}

function headerName(line: string): string {
  const colon = line.indexOf(':')
  return colon === -1 ? '' : line.slice(0, colon).trim().toLowerCase()
}

function matchesPassword(value: string, password: string): boolean {
  const [scheme, encoded] = value.split(/\s+/, 2)
  if (scheme?.toLowerCase() !== 'basic' || !encoded) return false
  const decoded = Buffer.from(encoded, 'base64').toString('utf8')
  const given = Buffer.from(decoded.slice(decoded.indexOf(':') + 1))
  const expected = Buffer.from(password)
  return given.length === expected.length && timingSafeEqual(given, expected)
}

/** The head sent to Temps: the agent's, with the session token as the only proxy credential. */
export function forwardedHead(lines: string[], token: string): string {
  const kept = lines.filter((line, index) => {
    if (index === 0) return true
    const name = headerName(line)
    return name !== 'proxy-authorization' && name !== 'proxy-connection'
  })
  return [...kept, `Proxy-Authorization: Bearer ${token}`, '', ''].join('\r\n')
}

function relay(
  socket: net.Socket,
  head: string,
  rest: Buffer,
  target: RelayTarget,
  handshakes: Slots,
): void {
  let upstream: tls.TLSSocket
  let connected = false
  let attempts = 0
  // Temps closes a connection it has no place for yet (it holds a few
  // unauthenticated handshakes per address), as a burst of parallel requests
  // can meet. Nothing was sent before the handshake, so trying again is safe.
  const retry = (): boolean => {
    if (attempts >= CONNECT_RETRIES || socket.destroyed) return false
    // Jitter, so agents sharing an address do not all come back at once.
    const base = CONNECT_RETRY_MS * 2 ** attempts
    attempts += 1
    setTimeout(wait, base + Math.random() * base)
    return true
  }
  const wait = () =>
    handshakes.acquire(open, CONNECT_TIMEOUT_MS, () => {
      if (socket.destroyed) return
      reply(
        socket,
        502,
        'Bad Gateway',
        `Cannot reach the Temps agent proxy at ${target.host}:${target.port}: ` +
          `no connection finished its handshake within ${CONNECT_TIMEOUT_MS / 1000} s`,
      )
    })
  const open = () => {
    // Temps holds a place for this connection until it has read and
    // authorized the head. Its first reply byte shows that has happened; a
    // reply that waits on DNS is not waited for past HANDSHAKE_HOLD_MS.
    let held = true
    let hold: ReturnType<typeof setTimeout> | undefined
    const release = () => {
      if (!held) return
      held = false
      clearTimeout(hold)
      handshakes.release()
    }
    if (socket.destroyed) {
      release()
      return
    }
    const attempt = tls.connect({
      host: target.host,
      port: target.port,
      servername: target.serverName,
      ca: [target.certificatePem],
      minVersion: 'TLSv1.3',
    })
    upstream = attempt
    attempt.once('data', release)
    attempt.once('close', release)
    let timedOut = false
    attempt.setTimeout(CONNECT_TIMEOUT_MS, () => {
      if (connected) return
      timedOut = true
      attempt.destroy(new Error('timed out'))
    })
    attempt.once('secureConnect', () => {
      connected = true
      attempt.setTimeout(0)
      attempt.write(head)
      if (rest.length > 0) attempt.write(rest)
      hold = setTimeout(release, HANDSHAKE_HOLD_MS)
      attempt.pipe(socket)
      socket.pipe(attempt)
      socket.resume()
    })
    attempt.on('error', (error) => {
      if (connected) {
        socket.destroy()
        return
      }
      attempt.destroy()
      // A timeout already waited long enough; anything else is retried.
      if (socket.destroyed || (!timedOut && retry())) return
      reply(
        socket,
        502,
        'Bad Gateway',
        `Cannot reach the Temps agent proxy at ${target.host}:${target.port}: ${error.message}`,
      )
    })
    // After a clean end, `pipe` ends the socket once its queued bytes are
    // written; destroying it here would drop the tail of the response. The
    // agent may still send something (a TLS close_notify) before its own end:
    // keep reading so that end arrives and the socket closes, and give up a
    // bounded wait after the response is fully written.
    attempt.on('close', () => {
      if (!connected) return
      if (!attempt.readableEnded) {
        socket.destroy()
        return
      }
      socket.resume()
      const linger = () => setTimeout(() => socket.destroy(), CLOSE_LINGER_MS).unref()
      if (socket.writableFinished) linger()
      else socket.once('finish', linger)
    })
  }
  socket.on('close', () => upstream?.destroy())
  wait()
}

function reply(
  socket: net.Socket,
  status: number,
  reason: string,
  message: string,
  headers: Record<string, string> = {},
): void {
  const body = `${message}\n`
  const lines = [
    `HTTP/1.1 ${status} ${reason}`,
    ...Object.entries(headers).map(([name, value]) => `${name}: ${value}`),
    'Content-Type: text/plain; charset=utf-8',
    `Content-Length: ${Buffer.byteLength(body)}`,
    'Connection: close',
    '',
    body,
  ]
  socket.end(lines.join('\r\n'))
}
