// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * One agent process in a sandbox, wired to this process's stdio.
 *
 * Uses the sandbox terminal WebSocket (`/v1/sandboxes/{id}/terminal`) with
 * `session_env=true`: the first frame carries the agent's credential, which
 * reaches only that process and is never stored with the sandbox.
 *
 * Two modes, chosen by whether stdin and stdout are both terminals:
 *
 * - **Interactive** (a person, or an ADE pane that gives the agent a PTY):
 *   raw mode, resize forwarding, Ctrl-P Ctrl-Q detaches and leaves the agent
 *   running.
 * - **Piped** (an ADE driving `claude -p --output-format stream-json`): the
 *   agent runs under the pipe helper (`pipe.ts`), so its stdout, stderr and
 *   stdin are real pipes carried as frames: stdout stays machine-readable,
 *   stderr goes to stderr, and the end of our stdin closes the agent's
 *   (at once when only our stdout is redirected and stdin is a terminal).
 *
 * Closing `temps run` (SIGTERM/SIGHUP from an ADE closing a pane, SIGINT from
 * Ctrl-C in piped mode or from a launcher) stops the remote agent too, like
 * a local process would. A
 * connection lost before the agent exits is an error, never a quiet detach.
 */

import type { IncomingMessage } from 'node:http'
import WebSocket from 'ws'

import type { StreamRewriter } from './path-map.js'
import {
  encodeFrame,
  encodeStdin,
  FRAME_EXIT,
  FRAME_STDERR,
  FRAME_STDIN_EOF,
  FRAME_STDOUT,
  FrameDecoder,
  splitBytes,
} from './pipe.js'
import type { StopSignal } from './workspace.js'
import { describeUpgradeRejection, readRejectionBody, terminalSize, terminalWsUrl } from '../sandbox/shell.js'

const HANDSHAKE_TIMEOUT_MS = 120_000
/** After a stop signal, how long to wait for the agent's exit before killing it. */
export const STOP_GRACE_MS = 5_000
/** How long the kill that follows an ignored stop may take before we leave unconfirmed. */
const KILL_WAIT_MS = 5_000
/**
 * Output queued for a slow local reader before we stop reading the socket.
 * Pausing pushes the slowdown back to the terminal agent, which drops output
 * for a connection that stays behind (piped mode then fails, see `pipe.ts`),
 * so a few MiB are absorbed here first.
 */
export const OUTPUT_HIGH_WATER = 8 * 1024 * 1024

const CTRL_P = 0x10
const CTRL_Q = 0x11

/**
 * Spots the detach sequence (Ctrl-P Ctrl-Q, as in `docker attach`) in TTY
 * input. Typed by hand the two keys arrive as separate chunks, so a trailing
 * Ctrl-P is held back until the next chunk shows whether Ctrl-Q follows; if
 * not, it is forwarded with that chunk.
 */
export class DetachDetector {
  private heldCtrlP = false

  push(chunk: Buffer): { forward: Buffer; detach: boolean } {
    let data = chunk
    if (this.heldCtrlP) {
      this.heldCtrlP = false
      data = Buffer.concat([Buffer.from([CTRL_P]), chunk])
    }
    for (let i = 0; i < data.length; i++) {
      if (data[i] !== CTRL_P) continue
      if (i + 1 === data.length) {
        this.heldCtrlP = true
        return { forward: data.subarray(0, i), detach: false }
      }
      if (data[i + 1] === CTRL_Q) return { forward: data.subarray(0, i), detach: true }
    }
    return { forward: data, detach: false }
  }
}
/**
 * How long a piped session waits, once connected, for the remote command to
 * say it is ready. Starting a shell and the pipe helper takes seconds; past
 * this the session fails instead of leaving a launcher waiting forever.
 */
export const READY_TIMEOUT_MS = 2 * 60 * 1000

/** A repeat of a stop signal within this long is the same signal, not a second one. */
const SAME_SIGNAL_MS = 1000

/** How often a stop request is repeated while the session winds down. */
const STOP_RETRY_MS = 1000

/** Output before the ready marker kept for an error report; past this it is dropped. */
const MAX_PRE_READY_BYTES = 64 * 1024

export interface SessionOptions {
  baseUrl: string
  apiKey: string
  sandboxId: string
  tab: string
  cmd: string
  env: Record<string, string>
  /**
   * Stop the remote program (called on local termination): `TERM` asks it
   * to exit; `KILL`, sent when it ignored that for the grace period, ends it
   * and everything it started. Resolves true when the program is known to
   * be gone.
   */
  stopRemote: (signal?: StopSignal) => Promise<boolean | void>
  /** Status lines; always stderr. */
  log: (msg: string) => void
  /**
   * Piped mode: the remote command prints this once its PTY is raw and the
   * pipe helper is starting. Stdin is not read before it, and everything
   * after it is frames.
   */
  readyMarker?: string
  /**
   * Interactive mode: the remote command prints this once its own checks
   * passed (the directory exists, the agent is installed), just before it
   * starts the agent. It is removed from the output and is what counts as
   * the launch; a tab whose command fails before it never launched.
   */
  startMarker?: string
  /** Rewrites applied to stdin before sending, and to stdout/stderr before printing (piped mode). */
  mapIn?: StreamRewriter
  mapOut?: StreamRewriter
  mapErr?: StreamRewriter
  /**
   * Called once the remote command says it is starting the agent (the
   * ready marker in piped mode, the start marker in interactive mode); not
   * when the tab merely opened, since its command can still fail before.
   */
  onLaunched?: () => void
  /** Override {@link STOP_GRACE_MS} (tests). */
  stopGraceMs?: number
  /**
   * Called before the session settles when a local reader stopped taking
   * the output, with a way to keep waiting for it (false: still stuck after
   * that long without progress). The queued output keeps the process alive.
   */
  onOutputPending?: (drained: (stallMs: number) => Promise<boolean>) => void
  /** Override {@link READY_TIMEOUT_MS} (tests). */
  readyTimeoutMs?: number
  /** Override {@link OUTPUT_HIGH_WATER} (tests). */
  outputHighWater?: number
}

export interface SessionResult {
  /** Exit code to return: the agent's, or 128+signal, or 1 when the connection was lost. */
  code: number
  /** True once the agent is known to have exited. */
  programExited: boolean
  /** The user detached (Ctrl-P Ctrl-Q) and the agent keeps running. */
  detached: boolean
  /** The connection ended before the agent exited and nobody asked it to. */
  lost: boolean
  /** The sandbox confirmed the agent's tab started (see {@link SessionOptions.onLaunched}). */
  launched: boolean
}

export function runAgentSession(opts: SessionOptions): Promise<SessionResult> {
  const tty = process.stdin.isTTY === true && process.stdout.isTTY === true
  const piped = opts.readyMarker !== undefined
  const { cols, rows } = tty ? terminalSize() : { cols: 200, rows: 50 }
  // Asked for only with variables to send: the server then takes the
  // terminal's input encrypted to the sandbox's worker node or not at all,
  // which a run that carries no credential has no reason to be refused by.
  const sendsEnv = Object.keys(opts.env).length > 0
  // api-coverage: GET /v1/sandboxes/{id}/terminal (a WebSocket upgrade, with session_env)
  const url = terminalWsUrl(opts.baseUrl, opts.sandboxId, {
    tab: opts.tab,
    cmd: opts.cmd,
    cols: String(cols),
    rows: String(rows),
    ...(sendsEnv ? { session_env: 'true' } : {}),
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
    let detached = false
    let stopping = false
    let stdinEnded = false
    let outputLost = false
    let exitFrameSeen = false
    let ready = !piped
    let readyTimer: ReturnType<typeof setTimeout> | undefined
    let startTimedOut = false
    let launched = false
    const markLaunched = () => {
      if (launched) return
      launched = true
      opts.onLaunched?.()
    }
    let preReady = Buffer.alloc(0)
    const marker = opts.readyMarker ? Buffer.from(opts.readyMarker, 'utf8') : null
    // Interactive output before the start marker is held back (bounded) so
    // the marker can be cut out even when it arrives in pieces.
    const startMark = !piped && opts.startMarker ? Buffer.from(opts.startMarker, 'utf8') : null
    let ttyPre = Buffer.alloc(0)
    let ttyStarted = startMark === null
    const frames = new FrameDecoder()

    // Backpressure: while a local reader is behind, stop reading the
    // socket (TCP then pushes back on the sandbox) until it catches up.
    const highWater = Math.max(1, opts.outputHighWater ?? OUTPUT_HIGH_WATER)
    let paused = false
    let stallTimer: ReturnType<typeof setTimeout> | undefined
    const behind = () => [stdout, stderr].filter((o) => !o.abandoned && o.pending >= highWater)
    const onTaken = () => {
      if (!paused) return
      clearTimeout(stallTimer)
      if (behind().length > 0) {
        watchStall()
        return
      }
      paused = false
      if (!settled) socket.resume()
    }
    // While paused the agent's exit cannot arrive either, so a reader that
    // takes nothing at all is given up on: the rest of its output is dropped
    // and the run carries on to its end and its final sync.
    const watchStall = () => {
      stallTimer = setTimeout(() => {
        for (const output of behind()) output.abandoned = true
        opts.log('temps run: the reader of the output stopped reading; dropping the rest of it.')
        onTaken()
      }, outputLimits.abandonMs)
    }
    // A reader that closed its end (`| head`, a launcher that went away)
    // costs only the output: the agent's work still reaches its final sync.
    const onClosed = (err: Error) =>
      opts.log(
        `temps run: the reader of the output closed it (${(err as NodeJS.ErrnoException).code ?? err.message}); ` +
          'dropping the rest. The agent carries on.',
      )
    surviveClosedReaders()
    const stdout = new LocalOutput(process.stdout, onTaken, onClosed)
    const stderr = new LocalOutput(process.stderr, onTaken, onClosed)
    const write = (output: LocalOutput, map: StreamRewriter | undefined, buf: Buffer) => {
      const out = map ? map.push(buf) : buf
      if (out.length === 0) return
      output.write(out)
      if (paused || settled || behind().length === 0) return
      paused = true
      socket.pause()
      watchStall()
    }
    const flush = (output: LocalOutput, map: StreamRewriter | undefined) => {
      const rest = map?.flush()
      if (rest && rest.length > 0) output.write(rest)
    }

    /** Send pieces in order, pausing stdin until the socket has taken them (backpressure). */
    const sendAll = (pieces: Buffer[]) => {
      if (pieces.length === 0 || socket.readyState !== WebSocket.OPEN) return
      process.stdin.pause()
      pieces.forEach((piece, i) => {
        const last = i === pieces.length - 1
        socket.send(piece, { binary: true }, () => {
          if (last && !settled && !stdinEnded) process.stdin.resume()
        })
      })
    }

    const detach = new DetachDetector()
    const onStdin = (raw: Buffer) => {
      if (socket.readyState !== WebSocket.OPEN) return
      if (tty) {
        const { forward, detach: leave } = detach.push(raw)
        if (forward.length > 0) sendAll(splitBytes(forward))
        if (leave) {
          detached = true
          socket.close()
        }
        return
      }
      const chunk = opts.mapIn ? opts.mapIn.push(raw) : raw
      if (chunk.length > 0) sendAll(encodeStdin(chunk))
    }
    const onStdinEnd = () => {
      stdinEnded = true
      if (!piped || socket.readyState !== WebSocket.OPEN) return
      const rest = opts.mapIn?.flush() ?? Buffer.alloc(0)
      sendAll([...encodeStdin(rest), encodeFrame(FRAME_STDIN_EOF)])
    }
    const startStdin = () => {
      // Piped, with our own stdin on a terminal (`temps run codex exec "…" |
      // tee log`, `out=$(temps run …)`): run locally, the agent would see
      // that terminal and leave it alone. Here its stdin is a pipe, and one
      // left open makes an agent that reads its input to the end (as `codex
      // exec` does, prompt or not) wait for a Ctrl-D nobody knows to type.
      // It gets the end of input at once instead, as with `< /dev/null`.
      if (piped && process.stdin.isTTY === true) {
        stdinEnded = true
        sendAll([encodeFrame(FRAME_STDIN_EOF)])
        return
      }
      process.stdin.on('data', onStdin)
      process.stdin.on('end', onStdinEnd)
      process.stdin.resume()
    }

    const onFrames = (data: Buffer) => {
      // After a gap nothing that follows can be trusted, or decoded.
      if (outputLost) return
      let decoded
      try {
        decoded = frames.push(data)
      } catch (e) {
        // Output is incomplete from here on: stop the agent rather than let
        // it carry on with nobody able to see what it does.
        opts.log(`temps run: ${(e as Error).message} Stopping the agent.`)
        outputLost = true
        // Already stopping for a signal: keep the status that reports it.
        if (!stopping) code = 1
        stopAgent()
        return
      }
      for (const f of decoded) {
        if (f.type === FRAME_STDOUT) write(stdout, opts.mapOut, f.payload)
        else if (f.type === FRAME_STDERR) write(stderr, opts.mapErr, f.payload)
        else if (f.type === FRAME_EXIT) {
          programExited = true
          exitFrameSeen = true
          if (!stopping) code = Number(f.payload.toString()) || 0
        }
      }
    }

    const onResize = () => {
      if (socket.readyState !== WebSocket.OPEN) return
      const size = terminalSize()
      socket.send(JSON.stringify({ type: 'resize', cols: size.cols, rows: size.rows }))
    }
    let stopTimer: ReturnType<typeof setTimeout> | undefined
    let stopRetry: ReturnType<typeof setInterval> | undefined
    let cancelledBeforeStart = false
    let stopScheduled = false
    let stoppingSince = 0
    let rejectedReattach = false
    // Settles once a stop sequence has run its course: the agent is known
    // to be gone, or the kill step finished. A session whose connection
    // closes mid-stop waits for it, because the tab outlives the socket.
    let endStop: () => void = () => undefined
    const stopDone = new Promise<void>((r) => {
      endStop = () => {
        if (stopTimer) clearTimeout(stopTimer)
        if (stopRetry) clearInterval(stopRetry)
        r()
      }
    })
    let socketGone = false
    let killing = false
    /**
     * Kill the agent and end the stop sequence, within a bound, saying so
     * when nothing confirmed that it is gone. Once: the grace period running
     * out and a second signal can both ask for it.
     */
    const killAgent = (killedMessage: string) => {
      if (killing) return
      killing = true
      if (stopTimer) clearTimeout(stopTimer)
      if (stopRetry) clearInterval(stopRetry)
      let killTimer: ReturnType<typeof setTimeout> | undefined
      const killed = opts.stopRemote('KILL').then(
        (r) => r === true,
        () => false,
      )
      const timedOut = new Promise<boolean>((r) => {
        killTimer = setTimeout(() => r(false), Math.min(KILL_WAIT_MS, opts.stopGraceMs ?? STOP_GRACE_MS))
      })
      void Promise.race([killed, timedOut]).then((confirmed) => {
        clearTimeout(killTimer)
        // Logged even when the session ended meanwhile: the kill is what
        // ended it, and the caller should know the agent did not stop.
        if (confirmed) opts.log(killedMessage)
        else if (!programExited) {
          opts.log(
            `temps run: could not confirm that the agent in sandbox ${opts.sandboxId} stopped (tab ${opts.tab}); ` +
              'it may still be running there.',
          )
        }
        socket.terminate()
        endStop()
      })
    }
    /**
     * Ask the agent to stop, repeatedly while its tab may still be starting,
     * and kill it if it has not exited after the grace period: a
     * disconnected tab keeps running, so leaving without this could leave it
     * changing the sandbox after we report that it stopped.
     */
    const stopAgent = (signal: Exclude<StopSignal, 'KILL'> = 'TERM') => {
      // Once: a second cause (a gap in the output while stopping for a
      // signal) must not schedule a second set of timers.
      if (stopScheduled) return
      stopScheduled = true
      stopping = true
      if (!stoppingSince) stoppingSince = Date.now()
      // The deadline starts now, not when the stop request returns: a server
      // that stopped answering must not keep us here.
      const grace = opts.stopGraceMs ?? STOP_GRACE_MS
      // A disconnected tab keeps running, so an agent that ignores the
      // request is killed before we leave, and we say whether that worked.
      stopTimer = setTimeout(
        () => killAgent(`temps run: the agent did not stop within ${Math.round(grace / 1000)}s; killed it.`),
        grace,
      )
      // The tab may still be starting, before the remote command has written
      // the pid the stop request kills by; ask again until we leave. With the
      // connection gone, no exit event will come: the answer that the agent
      // is gone is what ends the wait.
      const stop = () =>
        void opts
          .stopRemote(signal)
          .then((gone) => {
            if (gone === true && socketGone) endStop()
          })
          .catch(() => undefined)
      stop()
      stopRetry = setInterval(stop, Math.max(50, Math.min(STOP_RETRY_MS, grace / 3)))
    }
    const onSignal = (signal: NodeJS.Signals) => {
      if (stopping) {
        // The same signal can arrive twice at once (a dependency re-raising
        // it); only a later one is the user insisting.
        if (Date.now() - stoppingSince < SAME_SIGNAL_MS) return
        // A second signal: stop waiting for the agent and kill it. While
        // connecting there was nothing to stop, so nothing to kill.
        if (!cancelledBeforeStart) killAgent('temps run: killed the agent.')
        return
      }
      stopping = true
      stoppingSince = Date.now()
      code = signal === 'SIGINT' ? 130 : signal === 'SIGHUP' ? 129 : 143
      if (socket.readyState === WebSocket.CONNECTING) {
        // Nothing runs remotely yet: the tab opens only after the env frame
        // that `open` sends. Abandoning the connection is the whole stop.
        cancelledBeforeStart = true
        socket.terminate()
        return
      }
      stopAgent(signal === 'SIGINT' ? 'INT' : signal === 'SIGHUP' ? 'HUP' : 'TERM')
    }
    // SIGINT in both modes. Interactively Ctrl-C is a byte for the agent (the
    // terminal is raw) and never this signal, but a launcher or `kill -INT`
    // can still send it, and unhandled it would end this process with the
    // agent left running, the terminal left raw and no final sync.
    const signals: NodeJS.Signals[] = ['SIGINT', 'SIGTERM', 'SIGHUP']

    const cleanup = () => {
      if (rawMode && process.stdin.isTTY) process.stdin.setRawMode(false)
      rawMode = false
      process.stdin.removeListener('data', onStdin)
      process.stdin.removeListener('end', onStdinEnd)
      process.stdin.pause()
      process.stdout.removeListener('resize', onResize)
      for (const s of signals) process.removeListener(s, onSignal)
      if (stopTimer) clearTimeout(stopTimer)
      if (stopRetry) clearInterval(stopRetry)
      if (readyTimer) clearTimeout(readyTimer)
      clearTimeout(stallTimer)
    }
    const finish = async (err?: Error) => {
      if (settled) return
      settled = true
      if (stopScheduled && !programExited) {
        // Stopping, and the connection is gone before the agent said it
        // exited: keep the stop sequence (and the signal handlers, so a
        // second Ctrl-C still kills) until it is known to be over.
        socketGone = true
        await stopDone
      }
      // What a command that failed before starting the agent printed.
      if (ttyPre.length > 0) stdout.write(ttyPre)
      ttyPre = Buffer.alloc(0)
      flush(stdout, opts.mapOut)
      flush(stderr, opts.mapErr)
      cleanup()
      // Everything the agent printed reaches the reader before we report
      // back, unless the reader has stopped taking it.
      const allDrained = async (stallMs: number) =>
        (await Promise.all([stdout.drained(stallMs), stderr.drained(stallMs)])).every(Boolean)
      // A reader that closes its end while the run goes on to its final sync
      // empties the queue at once (every write fails), having taken only part
      // of the output: that is not delivered either.
      const delivered = async (stallMs: number) =>
        (await allDrained(stallMs)) && !stdout.abandoned && !stderr.abandoned
      if (!(await allDrained(outputLimits.settleMs))) opts.onOutputPending?.(delivered)
      // Never a success when part of the output was dropped.
      if (stdout.abandoned || stderr.abandoned) code = code || 1
      if (err) {
        reject(err)
        return
      }
      const lost = !programExited && !detached && !stopping && !outputLost && !startTimedOut
      if (lost) {
        opts.log(
          `temps run: lost the connection to sandbox ${opts.sandboxId} before the agent exited; ` +
            `it may still be running (tab ${opts.tab}).`,
        )
      }
      resolve({ code: lost ? code || 1 : code, programExited, detached, lost, launched })
    }

    for (const s of signals) process.on(s, onSignal)

    socket.on('open', () => {
      if (cancelledBeforeStart) return
      // The credential goes first, before the server opens the tab.
      if (sendsEnv) socket.send(JSON.stringify({ type: 'env', vars: opts.env }))
      if (tty) {
        process.stdin.setRawMode(true)
        rawMode = true
        process.stdout.on('resize', onResize)
      }
      // Piped mode waits for the marker: input sent earlier would reach a
      // PTY that is not raw yet, and nothing would bound it meanwhile.
      if (ready) {
        startStdin()
        return
      }
      const limit = opts.readyTimeoutMs ?? READY_TIMEOUT_MS
      readyTimer = setTimeout(() => {
        // Already stopping (a signal): its status stands, not a timeout's.
        if (ready || settled || stopping) return
        startTimedOut = true
        code = 1
        if (preReady.length > 0) process.stderr.write(preReady)
        opts.log(
          `temps run: the agent did not start in sandbox ${opts.sandboxId} within ${Math.round(limit / 1000)}s ` +
            `(tab ${opts.tab}); stopping it.`,
        )
        stopAgent()
      }, limit)
    })

    socket.on('message', (data: Buffer, isBinary: boolean) => {
      // Messages already queued when we turned down a reattach belong to the
      // tab's other session.
      if (rejectedReattach) return
      if (isBinary) {
        if (!piped) {
          if (!startMark) markLaunched()
          if (ttyStarted) {
            // Same bound as piped output: a slow terminal pauses the socket.
            write(stdout, undefined, data)
            return
          }
          ttyPre = Buffer.concat([ttyPre, data])
          const at = ttyPre.indexOf(startMark as Buffer)
          if (at !== -1) {
            const before = ttyPre.subarray(0, at)
            const rest = ttyPre.subarray(at + (startMark as Buffer).length)
            ttyPre = Buffer.alloc(0)
            ttyStarted = true
            markLaunched()
            if (before.length > 0) write(stdout, undefined, before)
            if (rest.length > 0) write(stdout, undefined, rest)
          } else if (ttyPre.length > MAX_PRE_READY_BYTES) {
            // Shell noise, not the marker: show it, keeping a tail that
            // could be the marker's first bytes.
            const keep = (startMark as Buffer).length - 1
            write(stdout, undefined, ttyPre.subarray(0, ttyPre.length - keep))
            ttyPre = Buffer.from(ttyPre.subarray(ttyPre.length - keep))
          }
          return
        }
        if (ready) {
          onFrames(data)
          return
        }
        preReady = Buffer.concat([preReady, data])
        const at = marker ? preReady.indexOf(marker) : -1
        if (at !== -1) {
          const rest = preReady.subarray(at + (marker as Buffer).length)
          preReady = Buffer.alloc(0)
          ready = true
          markLaunched()
          if (readyTimer) clearTimeout(readyTimer)
          // Not once shutting down (a signal, the startup deadline): input
          // queued meanwhile must not reach an agent being stopped.
          if (!stopping) startStdin()
          if (rest.length > 0) onFrames(rest)
        } else if (preReady.length > MAX_PRE_READY_BYTES) {
          // Keep the tail for the error report; the head was shell noise.
          preReady = preReady.subarray(preReady.length - MAX_PRE_READY_BYTES)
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
        if (event.existed === true && piped) {
          // Its output so far went to whoever started it; joining mid-stream
          // would split frames.
          rejectedReattach = true
          opts.log(`temps run: tab ${opts.tab} is already running; a piped session cannot attach to it.`)
          detached = true
          code = 1
          socket.close()
        } else if (event.existed === true && !ttyStarted) {
          // Rejoining a tab whose agent already started: its start marker
          // may have scrolled out of the bounded replay, so the tab's
          // existence is the launch.
          ttyStarted = true
          markLaunched()
          if (ttyPre.length > 0) write(stdout, undefined, ttyPre)
          ttyPre = Buffer.alloc(0)
        }
      } else if (event.type === 'exit') {
        // Exited before the helper started (a missing directory or perl):
        // what it printed explains why.
        if (!ready && preReady.length > 0) process.stderr.write(preReady)
        // Not after we stopped it or lost its output: a clean exit status
        // must not hide that the output is incomplete.
        if (!programExited && !stopping && !outputLost) {
          code = typeof event.code === 'number' ? event.code : event.signal ? 128 + event.signal : 1
        }
        if (piped && !ready && code === 0 && !stopping) {
          // A clean exit, but the sandbox never said the agent started: its
          // whole output was taken for startup noise. Not a success.
          opts.log("temps run: the agent's output never arrived from the sandbox (no start signal); treating the run as failed.")
          code = 1
        }
        if (piped && ready && !exitFrameSeen && !stopping && !outputLost) {
          // The helper always sends its exit frame last; without it the end
          // of the output never arrived either.
          opts.log("temps run: the end of the agent's output was lost on the way from the sandbox.")
          code = code || 1
        }
        programExited = true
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
        void finish(new Error(describeUpgradeRejection(status, body, opts.sandboxId)))
      })
    })
    socket.on('error', (err: Error) => {
      if (cancelledBeforeStart) {
        void finish()
        return
      }
      void finish(new Error(`Could not reach sandbox ${opts.sandboxId}: ${err.message}`))
    })
    socket.on('close', () => void finish())
  })
}

/** How long to wait for a local reader that takes none of the output; replaced in tests. */
export const outputLimits = {
  /** Before the end of the run goes on (the final sync). */
  settleMs: 10_000,
  /** Without any progress, before the rest of the output is given up on. */
  abandonMs: 5 * 60_000,
}

const surviving = new WeakSet<NodeJS.WriteStream>()

/**
 * Keep a local reader closing stdout or stderr from ending the process:
 * without a listener the stream's error (EPIPE) is thrown as an uncaught
 * exception, in the middle of a run or of a sync. For the rest of the
 * process, since syncing still logs after the session is over; writes report
 * their own failure through their callback.
 */
export function surviveClosedReaders(): void {
  for (const stream of [process.stdout, process.stderr]) {
    if (surviving.has(stream)) continue
    surviving.add(stream)
    stream.on('error', () => undefined)
  }
}

/**
 * A local output stream and how much written to it its reader has not
 * taken. Counted with write callbacks: under Bun a stream's
 * `writableLength` stays 0 and `writableNeedDrain` false however much is
 * queued.
 */
class LocalOutput {
  pending = 0
  /** Its reader was given up on, or closed its end: nothing more is written, so it sees a clean cut. */
  abandoned = false
  private readonly waiting = new Set<() => void>()

  constructor(
    private readonly stream: NodeJS.WriteStream,
    private readonly onTaken: () => void,
    private readonly onClosed: (err: Error) => void,
  ) {}

  write(buf: Buffer): void {
    if (this.abandoned) return
    this.pending += buf.length
    this.stream.write(buf, (err?: Error | null) => {
      this.pending -= buf.length
      // The reader closed its end: nothing written from here on can arrive.
      if (err && !this.abandoned) {
        this.abandoned = true
        this.onClosed(err)
      }
      this.onTaken()
      for (const taken of [...this.waiting]) taken()
    })
  }

  /** True once everything was taken; false after `stallMs` in which nothing was. */
  drained(stallMs: number): Promise<boolean> {
    if (this.pending === 0 || this.abandoned) return Promise.resolve(this.pending === 0)
    return new Promise((resolve) => {
      let timer: ReturnType<typeof setTimeout>
      const done = (ok: boolean) => {
        clearTimeout(timer)
        this.waiting.delete(taken)
        resolve(ok)
      }
      const arm = () => {
        timer = setTimeout(() => done(false), stallMs)
      }
      const taken = () => {
        clearTimeout(timer)
        if (this.pending === 0) done(true)
        else arm()
      }
      this.waiting.add(taken)
      arm()
    })
  }
}
