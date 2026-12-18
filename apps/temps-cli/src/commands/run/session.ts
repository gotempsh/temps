// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * One agent process in a sandbox, wired to this process's stdio.
 *
 * Uses the sandbox terminal WebSocket (`/v1/sandboxes/{id}/terminal`) with
 * `session_env=true`: the first frame carries the agent's credential, which
 * reaches only that process and is never stored with the sandbox.
 *
 * Two modes, chosen by whether stdin is a terminal:
 *
 * - **Interactive** (a person, or an ADE pane that gives the agent a PTY):
 *   raw mode, resize forwarding, Ctrl-P Ctrl-Q detaches and leaves the agent
 *   running.
 * - **Piped** (an ADE driving `claude -p --output-format stream-json`): the
 *   remote PTY is in raw mode, so bytes pass through unchanged; status
 *   messages go to stderr so stdout stays machine-readable.
 *
 * Closing `temps run` (SIGTERM/SIGHUP from an ADE closing a pane, Ctrl-C in
 * piped mode) stops the remote agent too, like a local process would.
 */

import type { IncomingMessage } from 'node:http'
import WebSocket from 'ws'

import type { StreamRewriter } from './path-map.js'
import { describeUpgradeRejection, readRejectionBody, terminalSize, terminalWsUrl } from '../sandbox/shell.js'

const HANDSHAKE_TIMEOUT_MS = 120_000

export interface SessionOptions {
  baseUrl: string
  apiKey: string
  sandboxId: string
  tab: string
  cmd: string
  env: Record<string, string>
  /** Stop the remote program (called on local termination). */
  stopRemote: () => Promise<void>
  /** Status lines; always stderr. */
  log: (msg: string) => void
  /**
   * When set, stdin is held and output dropped until the remote prints this
   * (it is printed once the remote PTY is in raw mode). Skipped when the tab
   * already existed, since a running program will not print it again.
   */
  readyMarker?: string
  /** Rewrites applied to stdin before sending, and to output before printing (piped mode). */
  mapIn?: StreamRewriter
  mapOut?: StreamRewriter
}

export interface SessionResult {
  /** Exit code to return: the agent's, or 128+signal. */
  code: number
  /** False when we detached and the agent keeps running. */
  programExited: boolean
}

export function runAgentSession(opts: SessionOptions): Promise<SessionResult> {
  const tty = process.stdin.isTTY === true && process.stdout.isTTY === true
  const { cols, rows } = tty ? terminalSize() : { cols: 200, rows: 50 }
  // api-coverage: GET /v1/sandboxes/{id}/terminal (a WebSocket upgrade, with session_env)
  const url = terminalWsUrl(opts.baseUrl, opts.sandboxId, {
    tab: opts.tab,
    cmd: opts.cmd,
    cols: String(cols),
    rows: String(rows),
    session_env: 'true',
  })
  const socket = new WebSocket(url, {
    headers: { Authorization: `Bearer ${opts.apiKey}` },
    handshakeTimeout: HANDSHAKE_TIMEOUT_MS,
  })

  return new Promise((resolve, reject) => {
    let settled = false
    let rawMode = false
    let code = 0
    let programExited = false
    let stopping = false
    let ready = opts.readyMarker === undefined
    let pendingOut = Buffer.alloc(0)
    const pendingIn: Buffer[] = []
    const marker = opts.readyMarker ? Buffer.from(opts.readyMarker, 'utf8') : null
    const emit = (buf: Buffer) => {
      const out = opts.mapOut ? opts.mapOut.push(buf) : buf
      if (out.length > 0) process.stdout.write(out)
    }
    const flushOut = () => {
      if (!opts.mapOut) return
      const rest = opts.mapOut.flush()
      if (rest.length > 0) process.stdout.write(rest)
    }
    const becomeReady = () => {
      ready = true
      for (const chunk of pendingIn.splice(0)) socket.send(chunk, { binary: true })
    }

    const onStdin = (raw: Buffer) => {
      if (socket.readyState !== WebSocket.OPEN) return
      const chunk = opts.mapIn ? opts.mapIn.push(raw) : raw
      if (chunk.length === 0) return
      if (tty) {
        // Ctrl-P Ctrl-Q detaches, as in `docker attach`.
        const i = chunk.indexOf(0x10)
        if (i !== -1 && chunk[i + 1] === 0x11) {
          socket.close()
          return
        }
      }
      if (!ready) {
        pendingIn.push(chunk)
        return
      }
      socket.send(chunk, { binary: true })
    }
    const onResize = () => {
      if (socket.readyState !== WebSocket.OPEN) return
      const size = terminalSize()
      socket.send(JSON.stringify({ type: 'resize', cols: size.cols, rows: size.rows }))
    }
    const onSignal = (signal: NodeJS.Signals) => {
      if (stopping) return
      stopping = true
      code = signal === 'SIGINT' ? 130 : signal === 'SIGHUP' ? 129 : 143
      void opts.stopRemote().finally(() => {
        // Give the exit event a moment to arrive, then leave regardless.
        setTimeout(() => socket.terminate(), 3000).unref()
      })
    }
    const signals: NodeJS.Signals[] = tty ? ['SIGTERM', 'SIGHUP'] : ['SIGINT', 'SIGTERM', 'SIGHUP']

    const cleanup = () => {
      if (rawMode && process.stdin.isTTY) process.stdin.setRawMode(false)
      rawMode = false
      process.stdin.removeListener('data', onStdin)
      process.stdin.pause()
      process.stdout.removeListener('resize', onResize)
      for (const s of signals) process.removeListener(s, onSignal)
    }
    const finish = (err?: Error) => {
      if (settled) return
      settled = true
      flushOut()
      cleanup()
      if (err) reject(err)
      else resolve({ code, programExited })
    }

    for (const s of signals) process.on(s, onSignal)

    socket.on('open', () => {
      // The credential goes first, before the server opens the tab.
      socket.send(JSON.stringify({ type: 'env', vars: opts.env }))
      if (tty) {
        process.stdin.setRawMode(true)
        rawMode = true
        process.stdout.on('resize', onResize)
      }
      process.stdin.on('data', onStdin)
      process.stdin.resume()
    })

    socket.on('message', (data: Buffer, isBinary: boolean) => {
      if (isBinary) {
        if (ready || !marker) {
          emit(data)
          return
        }
        pendingOut = Buffer.concat([pendingOut, data])
        const at = pendingOut.indexOf(marker)
        if (at !== -1) {
          const rest = pendingOut.subarray(at + marker.length)
          pendingOut = Buffer.alloc(0)
          if (rest.length > 0) emit(rest)
          becomeReady()
        } else if (pendingOut.length > 1024 * 1024) {
          // Never seen: do not buffer without bound; pass output through.
          emit(pendingOut)
          pendingOut = Buffer.alloc(0)
          becomeReady()
        }
        return
      }
      let event: {
        type?: string
        code?: number | null
        signal?: number | null
        message?: string
        existed?: boolean
      }
      try {
        event = JSON.parse(data.toString())
      } catch {
        return
      }
      if (event.type === 'ready') {
        // Reattached to a running program: it will not print the marker.
        if (event.existed === true && !ready) becomeReady()
      } else if (event.type === 'exit') {
        if (!ready && pendingOut.length > 0) emit(pendingOut)
        programExited = true
        if (!stopping) {
          code = typeof event.code === 'number' ? event.code : event.signal ? 128 + event.signal : 1
        }
        socket.close()
      } else if (event.type === 'error') {
        if (rawMode && process.stdin.isTTY) {
          process.stdin.setRawMode(false)
          rawMode = false
        }
        opts.log(`temps run: ${event.message ?? 'terminal error'}`)
        code = code || 1
      }
    })

    socket.on('unexpected-response', (_req, res: IncomingMessage) => {
      const status = res.statusCode ?? 0
      void readRejectionBody(res).then((body) => {
        res.destroy()
        finish(new Error(describeUpgradeRejection(status, body, opts.sandboxId)))
      })
    })
    socket.on('error', (err: Error) => {
      finish(new Error(`Could not reach sandbox ${opts.sandboxId}: ${err.message}`))
    })
    socket.on('close', () => finish())
  })
}
