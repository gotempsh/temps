// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  createReconnector,
  type ReconnectOptions,
} from '@/lib/stream-reconnect'

/**
 * - `connecting`: the first attempt has not been answered yet.
 * - `reconnecting`: the stream is down and another attempt is coming.
 * - `complete`: the server ended the stream; nothing more will arrive.
 * - `error`: the server keeps refusing the stream; only the user retries.
 */
export type LogStreamStatus =
  'connecting' | 'connected' | 'reconnecting' | 'complete' | 'error'

/**
 * What an ordinary request says about a stream that could not be opened. A
 * browser reports a refused WebSocket upgrade (401, 403, 404) exactly like an
 * unreachable server, so the two are told apart by asking over HTTP.
 */
export type StreamAccess =
  | { kind: 'unreachable' }
  /** The server answered; `refusal` says why it will not serve the stream. */
  | { kind: 'answered'; refusal?: string }

/** Failures in a row that the server answered before the stream gives up. */
export const MAX_REFUSED_ATTEMPTS = 3
/** An upgrade nobody answers stays pending for minutes; stop waiting here. */
export const STREAM_CONNECT_TIMEOUT_MS = 10_000
/** A connection that lasts this long works, whatever happened before it. */
export const STABLE_STREAM_MS = 2_000

export interface LogStreamOptions extends ReconnectOptions {
  checkAccess?: (signal: AbortSignal) => Promise<StreamAccess>
  /**
   * A server that ends the stream without having sent a line has nothing to
   * show. By default that is asked again a few times, because a container
   * that is still starting answers the same way.
   */
  emptyEndIsFinal?: boolean
}

// Keep ownership of callbacks and timers together: a socket closed by an
// effect cleanup must never overwrite the state of its replacement.
//
// Every socket asks for the same bounded tail, so a replacement socket
// starts by replaying lines the caller already holds. `message` is told,
// on the first frame of a replacement socket, that the socket was replaced;
// the caller decides which frame starts the replay (an error frame does not).
//
// An outage is retried for as long as it lasts (see `createReconnector`).
// Only failures the server itself answered count towards giving up: it
// refused the upgrade, accepted and dropped it, or closed it with an error.
export function connectLogStream(
  create: () => WebSocket,
  status: (state: LogStreamStatus, message?: string) => void,
  message: (event: MessageEvent, replacesBuffer: boolean) => void,
  { checkAccess, emptyEndIsFinal = false, ...timing }: LogStreamOptions = {}
): () => void {
  const setTimer = timing.schedule ?? setTimeout
  const clearTimer = timing.cancel ?? clearTimeout
  let disposed = false
  let socket: WebSocket | undefined
  let socketTimer: ReturnType<typeof setTimeout> | undefined
  let accessCheck: AbortController | undefined
  let refusals = 0
  let sockets = 0

  const detach = () => {
    if (socketTimer !== undefined) clearTimer(socketTimer)
    socketTimer = undefined
    if (!socket) return
    socket.onopen = socket.onmessage = socket.onerror = socket.onclose = null
    socket.close()
    socket = undefined
  }

  // The server answered and the stream still failed. Returns whether that
  // has now happened often enough to stop asking.
  const gaveUp = (reason: string) => {
    refusals += 1
    if (refusals < MAX_REFUSED_ATTEMPTS) return false
    reconnector.cancel()
    accessCheck?.abort()
    detach()
    status('error', reason)
    return true
  }

  const retry = () => {
    status('reconnecting')
    reconnector.schedule()
  }

  // Runs beside the next attempt, never ahead of it: a slow answer must not
  // delay a stream that would connect.
  const askWhy = () => {
    if (!checkAccess) return
    accessCheck?.abort()
    const check = new AbortController()
    accessCheck = check
    void checkAccess(check.signal).then(
      (access) => {
        if (disposed || check.signal.aborted) return
        if (access.kind === 'answered') {
          gaveUp(access.refusal ?? 'The log stream could not be opened')
        }
      },
      () => {
        // Not being able to ask is not an answer.
      }
    )
  }

  const connect = () => {
    if (disposed) return
    if (sockets === 0) status('connecting')
    const replacement = sockets++ > 0
    let opened = false
    let received = false
    let ws: WebSocket
    try {
      ws = create()
    } catch (error) {
      status(
        'error',
        error instanceof Error ? error.message : 'Connection failed'
      )
      return
    }
    socket = ws
    const current = () => !disposed && socket === ws
    socketTimer = setTimer(() => {
      if (!current()) return
      detach()
      retry()
    }, STREAM_CONNECT_TIMEOUT_MS)
    ws.onopen = () => {
      if (!current()) return
      opened = true
      accessCheck?.abort()
      if (socketTimer !== undefined) clearTimer(socketTimer)
      socketTimer = setTimer(() => {
        socketTimer = undefined
        refusals = 0
        reconnector.reset()
      }, STABLE_STREAM_MS)
      status('connected')
    }
    ws.onmessage = (event) => {
      if (!current()) return
      const replacesBuffer = replacement && !received
      received = true
      message(event, replacesBuffer)
    }
    // Browsers emit error followed by close. Only close decides whether
    // to retry, avoiding a red flash and duplicate error notifications.
    ws.onerror = () => {}
    ws.onclose = (event) => {
      if (!current()) return
      const brief = socketTimer !== undefined
      detach()
      if (event.code === 1000 && (received || emptyEndIsFinal)) {
        status('complete')
        return
      }
      if (!opened && event.code === 1006) {
        retry()
        askWhy()
        return
      }
      // Dropped while it was working: an outage until shown otherwise.
      if (event.code === 1006 && !brief) {
        retry()
        return
      }
      const reason =
        event.reason || `Log stream closed unexpectedly (${event.code})`
      if (!gaveUp(reason)) retry()
    }
  }

  const reconnector = createReconnector(connect, timing)
  connect()
  return () => {
    disposed = true
    reconnector.cancel()
    accessCheck?.abort()
    detach()
  }
}
