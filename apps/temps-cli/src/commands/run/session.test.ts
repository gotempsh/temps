// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import type { AddressInfo } from 'node:net'
import { WebSocketServer, type WebSocket as ServerSocket } from 'ws'

import { encodeFrame, FRAME_EXIT, FRAME_STDERR, FRAME_STDOUT } from './pipe.js'
import { runAgentSession, type SessionResult } from './session.js'
import { READY_MARKER } from './workspace.js'

/** A stand-in for the terminal endpoint that plays a script once the env frame arrives. */
function fakeTerminal(script: (ws: ServerSocket) => void): Promise<{ url: string; close: () => void }> {
  return new Promise((resolve) => {
    const wss = new WebSocketServer({ port: 0, host: '127.0.0.1' }, () => {
      const { port } = wss.address() as AddressInfo
      resolve({ url: `http://127.0.0.1:${port}`, close: () => wss.close() })
    })
    wss.on('connection', (ws) => {
      ws.once('message', () => script(ws))
    })
  })
}

const servers: Array<() => void> = []
afterEach(() => {
  for (const close of servers.splice(0)) close()
})

/** Run a piped session, capturing what it writes to stdout, stderr and the log. */
async function session(script: (ws: ServerSocket) => void) {
  const server = await fakeTerminal(script)
  servers.push(server.close)
  const out: string[] = []
  const err: string[] = []
  const logs: string[] = []
  const realOut = process.stdout.write.bind(process.stdout)
  const realErr = process.stderr.write.bind(process.stderr)
  process.stdout.write = ((chunk: string | Uint8Array) => {
    out.push(Buffer.from(chunk).toString())
    return true
  }) as typeof process.stdout.write
  process.stderr.write = ((chunk: string | Uint8Array) => {
    err.push(Buffer.from(chunk).toString())
    return true
  }) as typeof process.stderr.write
  let result: SessionResult
  try {
    result = await runAgentSession({
      baseUrl: server.url,
      apiKey: 'tk_test',
      sandboxId: 'sbx_test',
      tab: 'run-test',
      cmd: 'agent',
      env: {},
      stopRemote: async () => undefined,
      log: (m) => logs.push(m),
      readyMarker: READY_MARKER,
    })
  } finally {
    process.stdout.write = realOut
    process.stderr.write = realErr
  }
  return { result, stdout: out.join(''), stderr: err.join(''), logs }
}

describe.skipIf(process.stdin.isTTY === true)('piped session', () => {
  test('stdout and stderr frames go to their own streams, and the exit status is returned', async () => {
    const r = await session((ws) => {
      ws.send(Buffer.from(`noise before the helper${READY_MARKER}`))
      ws.send(
        Buffer.concat([
          encodeFrame(FRAME_STDOUT, Buffer.from('{"type":"result"}\n')),
          encodeFrame(FRAME_STDERR, Buffer.from('warning: something\n')),
          encodeFrame(FRAME_EXIT, Buffer.from('7')),
        ]),
      )
      ws.send(JSON.stringify({ type: 'exit', code: 7 }))
      ws.close()
    })
    expect(r.stdout).toBe('{"type":"result"}\n')
    expect(r.stderr).toBe('warning: something\n')
    expect(r.result).toEqual({ code: 7, programExited: true, detached: false, lost: false })
  })

  test('a connection that drops before the agent exits is a failure, not a detach', async () => {
    const r = await session((ws) => {
      ws.send(Buffer.from(READY_MARKER))
      ws.send(encodeFrame(FRAME_STDOUT, Buffer.from('partial')))
      ws.close()
    })
    expect(r.stdout).toBe('partial')
    expect(r.result.lost).toBe(true)
    expect(r.result.programExited).toBe(false)
    expect(r.result.code).toBe(1)
    expect(r.logs.join('\n')).toContain('lost the connection to sandbox sbx_test')
  })

  test('a program that fails before the helper starts shows why', async () => {
    const r = await session((ws) => {
      ws.send(Buffer.from('sh: cd: /home/temps/workspace/x: No such file or directory\n'))
      ws.send(JSON.stringify({ type: 'exit', code: 127 }))
      ws.close()
    })
    expect(r.stderr).toContain('No such file or directory')
    expect(r.stdout).toBe('')
    expect(r.result.code).toBe(127)
  })

  test('a piped session refuses to join a tab that is already running', async () => {
    const r = await session((ws) => {
      ws.send(JSON.stringify({ type: 'ready', existed: true }))
    })
    expect(r.result.code).toBe(1)
    expect(r.result.lost).toBe(false)
    expect(r.logs.join('\n')).toContain('already running')
  })
})
